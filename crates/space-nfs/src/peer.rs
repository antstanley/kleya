//! Which operating-system user owns the socket at the other end of a connection.
//!
//! The kernel's NFS client connects from sockets of uid 0. Only it, root and the owner of the
//! mount may talk to the server, which is what makes the uid inside a request trustworthy.

/// Whether a socket of `uid` may connect to the server of `owner_uid`.
#[must_use]
pub const fn may_connect(uid: u32, owner_uid: u32) -> bool {
    uid == 0 || uid == owner_uid
}

/// Lookup in `/proc/net/tcp`, the kernel's table of `IPv4` TCP sockets.
#[cfg(target_os = "linux")]
pub mod tcp_table {
    use crate::limits::{PEER_LOOKUP_ATTEMPTS_MAX, PEER_LOOKUP_TIMEOUT_MS, PEER_ROW_BYTES_MAX};
    use std::{
        fs::File,
        future::Future,
        io::{self, BufRead, BufReader, Read},
        net::SocketAddrV4,
        path::Path,
        time::{Duration, Instant},
    };

    const TCP_TABLE_PATH: &str = "/proc/net/tcp";
    /// Socket state `TCP_ESTABLISHED`.
    const ESTABLISHED: &str = "01";
    /// Uid that the table shows for every user whom the reader's user namespace does not know.
    const OVERFLOW_UID: u32 = 65_534;

    /// What one row of the table says about a connection.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum RowMatch {
        /// The row describes another socket.
        OtherSocket,
        /// The row describes the connecting socket, which belongs to this uid.
        OwnedBy(u32),
        /// The row describes the connecting socket but does not name its owner: the socket is
        /// closed, in which case the kernel reports uid 0, its uid stands for several users, or
        /// the row cannot be read.
        Unusable,
    }

    /// Compare one row with the socket at `peer` that is connected to `server`.
    #[must_use]
    pub fn match_row(row: &str, peer: SocketAddrV4, server: SocketAddrV4) -> RowMatch {
        let mut fields = row.split_ascii_whitespace();
        let (local, remote) = (fields.nth(1), fields.next());
        let expected = [table_address(peer), table_address(server)];
        if [local, remote] != [Some(expected[0].as_str()), Some(expected[1].as_str())] {
            return RowMatch::OtherSocket;
        }
        // After the state: queue sizes, timer, retransmits, uid, timeout, inode.
        let state = fields.next();
        let uid = fields.nth(3).and_then(|uid| uid.parse::<u32>().ok());
        let inode = fields.nth(1).and_then(|inode| inode.parse::<u64>().ok());
        match (state, uid, inode) {
            (Some(ESTABLISHED), Some(uid), Some(inode)) if inode != 0 && uid != OVERFLOW_UID => {
                RowMatch::OwnedBy(uid)
            }
            _ => RowMatch::Unusable,
        }
    }

    /// An address as the table prints it: the four bytes as one number in the machine's byte
    /// order, then the port.
    fn table_address(address: SocketAddrV4) -> String {
        let ip = u32::from_ne_bytes(address.ip().octets());
        format!("{ip:08X}:{:04X}", address.port())
    }

    /// Find the owner of the connecting socket in one reading of the table, line by line.
    ///
    /// `Ok(None)` means that the socket is not listed.
    fn owner_in_table(
        table: impl Read,
        (peer, server): (SocketAddrV4, SocketAddrV4),
        deadline: Instant,
    ) -> io::Result<Option<u32>> {
        let mut reader = BufReader::new(table);
        let mut row = String::new();
        loop {
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            row.clear();
            let limit = PEER_ROW_BYTES_MAX as u64;
            let read = reader.by_ref().take(limit).read_line(&mut row)?;
            if read == 0 {
                return Ok(None);
            }
            if read == PEER_ROW_BYTES_MAX && !row.ends_with('\n') {
                return Err(io::Error::other("socket table row is too long"));
            }
            match match_row(&row, peer, server) {
                RowMatch::OtherSocket => {}
                RowMatch::OwnedBy(uid) => return Ok(Some(uid)),
                RowMatch::Unusable => {
                    return Err(io::Error::other("the connecting socket has no known owner"));
                }
            }
        }
    }

    /// Read the table at `path` until the socket is listed, at most `PEER_LOOKUP_ATTEMPTS_MAX`
    /// times.
    fn owner_with_retries(
        path: &Path,
        ends: (SocketAddrV4, SocketAddrV4),
        deadline: Instant,
    ) -> io::Result<u32> {
        assert_ne!(ends.0, ends.1);
        for _ in 0..PEER_LOOKUP_ATTEMPTS_MAX {
            if let Some(uid) = owner_in_table(File::open(path)?, ends, deadline)? {
                return Ok(uid);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the connecting socket is not in the socket table",
        ))
    }

    /// Uid that owns the socket at `peer`, which is connected to `server`.
    ///
    /// Fails if the table cannot be read, does not name an owner, or gives no answer within
    /// `PEER_LOOKUP_TIMEOUT_MS`.
    pub async fn socket_owner(peer: SocketAddrV4, server: SocketAddrV4) -> io::Result<u32> {
        let limit = Duration::from_millis(PEER_LOOKUP_TIMEOUT_MS);
        // The thread that reads the table cannot be cancelled, so it watches the time as well.
        let deadline = Instant::now() + limit;
        let lookup = tokio::task::spawn_blocking(move || {
            owner_with_retries(Path::new(TCP_TABLE_PATH), (peer, server), deadline)
        });
        within_limit(async { lookup.await.map_err(io::Error::other)? }).await
    }

    async fn within_limit(lookup: impl Future<Output = io::Result<u32>>) -> io::Result<u32> {
        let limit = Duration::from_millis(PEER_LOOKUP_TIMEOUT_MS);
        tokio::time::timeout(limit, lookup)
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::net::Ipv4Addr;

        const PEER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 43_210);
        const SERVER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 2_049);

        fn row(local: SocketAddrV4, remote: SocketAddrV4, state: &str, uid: &str) -> String {
            let (local, remote) = (table_address(local), table_address(remote));
            format!(
                "   7: {local} {remote} {state} 00000000:00000000 00:00000000 00000000 \
                 {uid}        0 41234 1 0000000000000000 20 4 0 10 -1"
            )
        }

        fn soon() -> Instant {
            Instant::now() + Duration::from_secs(60)
        }

        fn find(table: &str) -> io::Result<Option<u32>> {
            owner_in_table(table.as_bytes(), (PEER, SERVER), soon())
        }

        #[test]
        fn a_row_names_the_owner_only_of_an_established_socket() {
            for uid in [0, 1_000, OVERFLOW_UID - 1, OVERFLOW_UID + 1, u32::MAX] {
                let row = row(PEER, SERVER, "01", &uid.to_string());
                assert_eq!(match_row(&row, PEER, SERVER), RowMatch::OwnedBy(uid));
            }
            for state in ["02", "03", "06", "08", "0A", "1", ""] {
                let row = row(PEER, SERVER, state, "1000");
                assert_eq!(match_row(&row, PEER, SERVER), RowMatch::Unusable, "{state}");
            }
            let closed = row(PEER, SERVER, "01", "0").replace(" 41234 ", " 0 ");
            assert_eq!(match_row(&closed, PEER, SERVER), RowMatch::Unusable);
        }

        #[test]
        fn rows_of_other_sockets_and_malformed_rows_name_nobody() {
            let other = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 43_211);
            let elsewhere = SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 2), PEER.port());
            for (local, remote) in [
                (SERVER, PEER),
                (other, SERVER),
                (elsewhere, SERVER),
                (PEER, other),
            ] {
                let row = row(local, remote, "01", "1000");
                assert_eq!(match_row(&row, PEER, SERVER), RowMatch::OtherSocket);
            }
            for text in ["", "sl local_address rem_address st", "7:", "garbage"] {
                assert_eq!(match_row(text, PEER, SERVER), RowMatch::OtherSocket);
            }
            let whole = row(PEER, SERVER, "01", "1000");
            let words: Vec<&str> = whole.split_ascii_whitespace().collect();
            for kept in 3..10 {
                let cut = words[..kept].join(" ");
                assert_eq!(match_row(&cut, PEER, SERVER), RowMatch::Unusable, "{cut}");
            }
            for uid in ["-1", "4294967296", "root", "65534"] {
                let row = row(PEER, SERVER, "01", uid);
                assert_eq!(match_row(&row, PEER, SERVER), RowMatch::Unusable, "{uid}");
            }
        }

        #[test]
        fn the_table_is_searched_row_by_row() {
            let other = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9);
            let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when\n";
            let mine = row(PEER, SERVER, "01", "1000");
            let theirs = row(other, SERVER, "01", "0");
            let table = format!("{header}{theirs}\n{mine}\n");
            assert_eq!(find(&table).unwrap(), Some(1_000));
            assert_eq!(find(&format!("{header}{theirs}\n")).unwrap(), None);
            let closing = row(PEER, SERVER, "06", "0");
            assert!(find(&format!("{header}{closing}\n")).is_err());
        }

        #[test]
        fn a_row_that_is_too_long_ends_the_search() {
            let fits = format!("{}\n", "x".repeat(PEER_ROW_BYTES_MAX - 1));
            assert_eq!(find(&fits).unwrap(), None);
            let long = format!("{}\n", "x".repeat(PEER_ROW_BYTES_MAX));
            assert!(find(&long).is_err());
        }

        #[test]
        fn a_missing_table_or_row_refuses_the_connection() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("tcp");
            let ends = (PEER, SERVER);
            assert!(owner_with_retries(&path, ends, soon()).is_err());
            std::fs::write(&path, "header\n").unwrap();
            let absent = owner_with_retries(&path, ends, soon()).unwrap_err();
            assert_eq!(absent.kind(), io::ErrorKind::NotFound);
            std::fs::write(&path, row(PEER, SERVER, "01", "1000")).unwrap();
            assert_eq!(owner_with_retries(&path, ends, soon()).unwrap(), 1_000);
            let late = owner_with_retries(&path, ends, Instant::now()).unwrap_err();
            assert_eq!(late.kind(), io::ErrorKind::TimedOut);
        }

        #[tokio::test(start_paused = true)]
        async fn an_answer_counts_only_within_the_limit() {
            let answer_after = |millis: u64| async move {
                tokio::time::sleep(Duration::from_millis(millis)).await;
                Ok(1_000)
            };
            let early = within_limit(answer_after(PEER_LOOKUP_TIMEOUT_MS - 1)).await;
            assert_eq!(early.unwrap(), 1_000);
            let last = within_limit(answer_after(PEER_LOOKUP_TIMEOUT_MS)).await;
            assert_eq!(last.unwrap(), 1_000);
            let late = within_limit(answer_after(PEER_LOOKUP_TIMEOUT_MS + 1)).await;
            assert_eq!(late.unwrap_err().kind(), io::ErrorKind::TimedOut);
        }

        #[tokio::test]
        async fn this_process_owns_the_sockets_it_opens() {
            use std::os::unix::fs::MetadataExt;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let std::net::SocketAddr::V4(server) = listener.local_addr().unwrap() else {
                panic!("expected an IPv4 address");
            };
            let client = tokio::net::TcpStream::connect(server).await.unwrap();
            let std::net::SocketAddr::V4(peer) = client.local_addr().unwrap() else {
                panic!("expected an IPv4 address");
            };
            let me = std::fs::metadata("/proc/self").unwrap().uid();
            assert_eq!(socket_owner(peer, server).await.unwrap(), me);
            // The accepted end of a connection that its client has closed names no owner.
            drop(client);
            assert!(socket_owner(peer, server).await.is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::may_connect;

    #[test]
    fn only_root_and_the_owner_may_connect() {
        assert!(may_connect(0, 1_000));
        assert!(may_connect(1_000, 1_000));
        assert!(!may_connect(1_001, 1_000));
        assert!(!may_connect(1_000, 0));
        assert!(may_connect(0, 0));
    }
}
