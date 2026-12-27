//! How long the steps of a large copy take. It prints and asserts no times:
//!
//! ```console
//! KLEYA_COPY_TEST_FILES=100000 cargo nextest run --release -p space-daemon \
//!     --run-ignored only --no-capture -E 'test(measures_a_large_copy)'
//! ```

use super::local_copy_support::*;
use space_core::local_copy::PassPurpose;
use std::time::Instant;

#[test]
#[ignore = "takes long and prints times"]
fn measures_a_large_copy() {
    let files = std::env::var("KLEYA_COPY_TEST_FILES").map_or(10_000, |n| n.parse().unwrap());
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    for i in 0..files {
        copy.write(&format!("ws/dev/d{}/f{i}", i % 100), vec![b'x'; 6_000]);
        copy.write(&format!("ws/dev/target/{}/{i}", i % 100), "ignored");
    }
    let timed = |what: &str, copy: &mut Copy, work: &dyn Fn(&mut Copy)| {
        let begin = Instant::now();
        work(copy);
        println!("{what}: {:?}", begin.elapsed());
    };
    println!("{files} files of 6 kB, and as many that are ignored");
    timed("first pass", &mut copy, &|copy| drop(copy.settled_pass()));
    timed("awaited, not settled", &mut copy, &|copy| {
        copy.settled_pass();
    });
    timed("settling", &mut copy, &|copy| assert!(copy.settle() > 0));
    timed("awaited, settled", &mut copy, &|copy| {
        copy.settled_pass();
    });
    timed("background", &mut copy, &|copy| {
        copy.try_pass(PassPurpose::Background).unwrap();
    });
    assert!(copy.vfs.lookup_rel_path("ws/dev/target").unwrap().is_none());
    timed("end", &mut copy, &|copy| {
        assert_eq!(copy.end(&dev()), [""; 0]);
    });
    timed("copying in", &mut copy, &|copy| {
        copy.place(&dev()).unwrap();
    });
    copy.assert_same();
}
