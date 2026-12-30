//! Named bounds used throughout the workspace. Every magic number lives here.

#![allow(clippy::assertions_on_constants)]
#![allow(missing_docs)]

/// The largest list of digests (`blake3.sum` or `SHA256SUMS`) read from a release, in bytes.
pub const RELEASE_SUMS_BYTES_MAX: u64 = 65_536;

pub const CONFIG_BYTES_MAX: usize = 256 * 1024;
pub const USER_DATA_RAW_BYTES_MAX: usize = 16 * 1024;
pub const USER_DATA_GZIP_BYTES_MAX: usize = 16 * 1024;
pub const USER_DATA_BASE64_BYTES_MAX: usize = 21_848;
pub const TEMPLATES_COUNT_MAX: usize = 64;
pub const TAGS_PER_TEMPLATE_MAX: usize = 50;
pub const TAG_KEY_BYTES_MAX: usize = 128;
pub const TAG_VALUE_BYTES_MAX: usize = 256;
pub const INSTANCE_NAME_BYTES_MAX: usize = 63;
pub const KEY_NAME_BYTES_MAX: usize = 128;
pub const LAUNCH_WAIT_SECONDS_MAX: u32 = 600;
pub const LAUNCH_POLL_INTERVAL_SECONDS: u32 = 5;
/// Overall budget for the remote cloud-init command, including SSH startup.
pub const CLOUD_INIT_TIMEOUT_SECONDS: u64 = 900;
/// Node: what is read of the status record of `cloud-init` (64 KiB).
pub const CLOUD_INIT_STATUS_BYTES_MAX: u64 = 64 * 1024;
pub const SSH_PROBE_PORT: u16 = 22;
pub const SSH_PROBE_TIMEOUT_SECONDS: u32 = 180;
pub const SSH_PROBE_INTERVAL_SECONDS: u32 = 3;
pub const SSH_PROBE_TCP_TIMEOUT_MS: u32 = 2_000;
pub const AWS_CALL_TIMEOUT_SECONDS: u32 = 30;
pub const AWS_RETRY_ATTEMPTS_MAX: u32 = 5;
pub const AWS_RETRY_BACKOFF_BASE_MS: u32 = 200;
pub const AWS_RETRY_BACKOFF_CAP_MS: u32 = 5_000;
/// A login of IAM Identity Center that lasts for longer than this is not renewed now, in seconds.
pub const AWS_LOGIN_RENEW_SECONDS: u64 = 600;
/// The same for a login of `aws login`. It lasts for 15 minutes in all, so the reserve is smaller.
pub const AWS_CONSOLE_RENEW_SECONDS: u64 = 360;
/// How long before its end the AWS SDK renews a login of either kind, in seconds.
pub const AWS_SDK_RENEW_SECONDS: u64 = 300;
/// Longest wait for the program that renews an AWS login now, in seconds.
pub const AWS_LOGIN_LOCK_SECONDS: u64 = 5;
/// Pause between two attempts to take the lock beside the file with an AWS login.
pub const AWS_LOGIN_LOCK_POLL_MS: u64 = 50;
/// Pause after which a damaged file with an AWS login is read again, because somebody may write it.
pub const AWS_LOGIN_RECHECK_MS: u64 = 200;
/// Largest file with an AWS login that is looked at, in bytes (64 KiB).
pub const AWS_LOGIN_BYTES_MAX: u64 = 64 * 1024;
/// What the AWS SDK takes at worst for its three attempts to get credentials, in seconds.
pub const AWS_SDK_CREDENTIALS_SECONDS: u64 = 22;
/// Limit on getting AWS credentials through a login, with the lock and a repair, in seconds.
pub const AWS_CREDENTIALS_SECONDS: u64 = 30;

const _: () = assert!(AWS_LOGIN_RENEW_SECONDS > AWS_SDK_RENEW_SECONDS);
const _: () = assert!(AWS_CONSOLE_RENEW_SECONDS > AWS_SDK_RENEW_SECONDS);
const _: () = assert!(AWS_LOGIN_LOCK_POLL_MS > 0);
const _: () = assert!(AWS_LOGIN_LOCK_POLL_MS < AWS_LOGIN_LOCK_SECONDS * 1_000);
const _: () = assert!(
    AWS_CREDENTIALS_SECONDS * 1_000
        > (AWS_LOGIN_LOCK_SECONDS + AWS_SDK_CREDENTIALS_SECONDS) * 1_000 + AWS_LOGIN_RECHECK_MS
);
pub const HEX_DIGEST_BYTES: usize = 64;
pub const CAPABILITY_NAME_BYTES_MAX: usize = 32;
pub const PLUGIN_NAME_BYTES_MAX: usize = 32;
/// Name of a Library, in bytes.
pub const LIBRARY_NAME_BYTES_MAX: usize = 32;
/// Name of a stored secret or session preset, in bytes. A plugin `kleya-auth-<name>` can serve it,
/// so it is never longer than the name of a plugin.
pub const SECRET_NAME_BYTES_MAX: usize = 32;
/// Longest environment variable of a secret.
pub const SECRET_VARIABLE_BYTES_MAX: usize = 128;
/// Longest value of a stored secret. Each of its characters is one byte.
pub const SECRET_BYTES_MAX: usize = 8_192;
/// Stored secrets of one user.
pub const SECRETS_MAX: usize = 64;
/// Secrets that one command names.
pub const PRESETS_MAX: usize = 16;
/// Life of the copy of a stored secret in a daemon, unless the operator says another, in hours.
pub const SECRET_COPY_HOURS: u64 = 24;
/// Longest life that the operator can give the copy of a secret in a daemon, in hours.
pub const SECRET_COPY_HOURS_MAX: u64 = 168;
/// Length of an approval in advance, unless the operator says another, in hours.
pub const APPROVAL_HOURS: u64 = 12;
/// Longest approval in advance that the operator can give, in hours. The shortest is 1.
pub const APPROVAL_HOURS_MAX: u64 = 168;
/// CLI: wait for the answer to the question of `kleya creds approve`, in seconds.
pub const APPROVAL_PROMPT_SECONDS: u64 = 60;
/// How long a Node waits for the request that names the secrets of a run, before it wipes them.
pub const RUN_CREDENTIALS_SECONDS: u64 = 60;
/// Packets with secrets of runs that wait on a Node at the same time.
pub const RUN_CREDENTIALS_MAX: usize = 16;
/// Longest packet with the secrets of one run, in bytes of JSON (32 KiB). It has to fit a frame
/// after base64, beside the binding of the Node.
pub const RUN_CREDENTIALS_BYTES_MAX: usize = 32_768;
/// Size at which the list of deliveries takes no more entries (64 MiB). With one entry each
/// minute, it is reached after some four months.
pub const DELIVERIES_BYTES_MAX: u64 = 64 * 1024 * 1024;
pub const ALPN_BYTES_MAX: usize = 64;
pub const IPC_FRAME_BYTES_MAX: usize = 65_536;
pub const STREAM_CLAIM_TTL_SECONDS: u64 = 10;
pub const STREAM_COPY_BUF_BYTES: usize = 256 * 1024;
/// Bytes of an artifact that a copy leaves to the operating system before it waits until they are
/// stored (4 MiB). An interrupted copy cannot end before that.
pub const ARTIFACT_UNSTORED_BYTES_MAX: u64 = 4 * 1024 * 1024;
/// Time that an interrupted copy of an artifact has to remove its file, in seconds.
pub const ARTIFACT_INTERRUPT_SECONDS_MAX: u64 = 20;
/// Longest path of a chosen place for a local store, with the name of the Space, in bytes.
///
/// macOS allows 1,024 bytes for a whole path, and Kleya's own files lie below this one.
pub const STORE_PATH_BYTES_MAX: usize = 768;
/// Largest `store-location.json` or `place.json` a host will read, in bytes (32 KiB).
pub const STORE_LOCATION_BYTES_MAX: usize = 32_768;
/// Limit on looking at a chosen place, whose volume may not answer, in seconds.
pub const STORE_PLACE_CHECK_TIMEOUT_SECONDS: u64 = 5;

const _: () = assert!(ARTIFACT_UNSTORED_BYTES_MAX >= STREAM_COPY_BUF_BYTES as u64);
pub const ENROLL_HELPER_TIMEOUT_SECONDS: u64 = 30;
pub const ENROLL_HELPER_OUTPUT_BYTES_MAX: usize = 65_536;
/// Node: wait for the stream that carries a pushed binary.
pub const BINARY_PUSH_ACCEPT_SECONDS_MAX: u64 = 30;
/// Node: the whole body of a pushed binary, and the end of its stream.
pub const BINARY_PUSH_BODY_SECONDS_MAX: u64 = 900;
/// Controller: a push in all, from its frame to the Node's answer.
pub const BINARY_PUSH_EXCHANGE_SECONDS_MAX: u64 = 1_020;
/// Node: one `systemctl` call that changes a unit.
pub const UNIT_COMMAND_SECONDS_MAX: u64 = 30;
/// Node: one `systemctl` call that asks for the state of a unit.
pub const UNIT_STATE_SECONDS_MAX: u64 = 5;
/// Node: the start of the daemon of a Space, until it has registered.
pub const SPACE_START_SECONDS_MAX: u64 = 50;
/// Node: what is read of each output stream of one `systemctl` call.
pub const UNIT_OUTPUT_BYTES_MAX: u64 = 4_096;
/// Node: one run of a staged `kleyad` that must print its revision.
pub const CORE_UPDATE_REVISION_CHECK_SECONDS_MAX: u64 = 20;
/// Node: time a pushed `kleyad` has to be confirmed by its controller.
pub const CORE_UPDATE_PROBATION_SECONDS: u64 = 120;
/// Node: added to the probation for the start of the pushed `kleyad`.
pub const CORE_UPDATE_STARTUP_GRACE_SECONDS: u64 = 30;
/// CLI: wait for an updated Node to return on its new revision.
pub const CORE_UPDATE_CONFIRM_SECONDS_MAX: u64 = 240;
/// CLI: pause after each failed attempt to reach an updated Node.
pub const CORE_UPDATE_POLL_SECONDS: u64 = 2;
/// Controller: a revocation notice to a Node in all, with the wait for other requests.
pub const REVOKE_NOTICE_TIMEOUT_SECONDS: u64 = 30;
/// `kleyad`: requests to Nodes that set up a `kleya/core/1` session at the same time. Further ones
/// wait.
pub const CORE_SETUPS_MAX: usize = 32;
/// `kleyad`: data that a peer may have in flight on one connection before it is authenticated.
pub const UNAUTHENTICATED_RECEIVE_WINDOW_BYTES: u32 = 65_536;
/// `kleyad`: bidirectional streams that a peer may have open before it is authenticated.
pub const UNAUTHENTICATED_BI_STREAMS_MAX: u32 = 1;
/// `kleyad`: unidirectional streams that a peer may have open before it is authenticated.
pub const UNAUTHENTICATED_UNI_STREAMS_MAX: u32 = 0;
/// `kleyad`: streams of each kind that an authenticated peer may have open.
pub const AUTHENTICATED_STREAMS_MAX: u32 = 100;
/// `kleyad`: incoming QUIC handshakes in progress.
pub const HANDSHAKING_DIALS_MAX: usize = 256;
/// `kleyad`: incoming `capability-e2e` connections not yet reported as authenticated.
pub const UNAUTHENTICATED_SESSIONS_MAX: usize = 64;
/// `kleyad`: wait for the opening stream of a connection and its `route_key`, in all.
pub const ROUTE_KEY_READ_TIMEOUT_SECONDS: u64 = 5;
/// `kleyad`: age at which an unauthenticated `capability-e2e` connection is closed.
pub const SESSION_AUTH_TIMEOUT_SECONDS: u64 = 20;
/// `kleyad`: pause between two checks for unauthenticated connections past their age limit.
pub const UNAUTHENTICATED_PRUNE_INTERVAL_SECONDS: u64 = 1;
/// `kleyad`: dials of one source that may end unauthenticated in one period. Further dials of
/// the source are ignored until the period is over.
pub const FAILED_DIALS_PER_SOURCE_MAX: u32 = 1_024;
/// `kleyad`: period of [`FAILED_DIALS_PER_SOURCE_MAX`]. The QUIC library keeps a closed
/// connection for up to this long.
pub const FAILED_DIALS_PERIOD_SECONDS: u64 = 60;
/// `kleyad`: wait for a local client to take one response or notification before it is dropped.
pub const BUS_WRITE_TIMEOUT_SECONDS: u64 = 30;
/// Local sockets: first pause after a failed `accept`. It doubles with each further failure.
pub const ACCEPT_RETRY_DELAY_MIN_MS: u64 = 50;
/// Local sockets: longest pause after a failed `accept`.
pub const ACCEPT_RETRY_DELAY_MAX_MS: u64 = 1_000;
/// CLI: wait for one Space to unmount on a Node that is to be terminated.
pub const TERMINATE_UNMOUNT_TIMEOUT_SECONDS: u64 = 35;
/// CLI: pause before a Space that a Node does not know is asked for again. It is unknown for up
/// to 2 s while its daemon registers once more.
pub const TERMINATE_RECHECK_SECONDS: u64 = 3;
/// CLI: age of the record of a Node from which a provider that does not know the Node is right. A
/// provider can take minutes to show a new one.
pub const NODE_RECORD_SETTLE_SECONDS: u64 = 600;
/// Node: time that systemd gives a Space's daemon to unmount and flush before it kills it.
pub const SPACE_STOP_TIMEOUT_SECONDS: u64 = 90;
/// Node: part of the memory that `kleya-noded` and all programs that it starts may use together.
/// The rest is for `kleyad`, `kleya-spaced` and the system.
pub const NODE_PROGRAMS_MEMORY_PERCENT: u64 = 85;
/// Node: part of the memory for all programs that one session may use unless it has a limit.
pub const SESSION_MEMORY_PERCENT: u64 = 80;
/// Node: smallest limit that a session can get, 64 MiB. A login shell needs a few of them.
pub const SESSION_MEMORY_BYTES_MIN: u64 = 64 << 20;
/// Node: largest limit that a session can get, 16 TiB.
pub const SESSION_MEMORY_BYTES_MAX: u64 = 16 << 40;
/// Node: smallest `oom_score_adj` with which a program of a session starts. The kernel then ends
/// it before a daemon of Kleya, which has 0.
pub const SESSION_OOM_SCORE_ADJ: i32 = 500;
/// Linux: variable that tells glibc how many arenas a process may have.
pub const MALLOC_ARENAS_VARIABLE: &str = "MALLOC_ARENA_MAX";
/// Linux: arenas of a Space's daemon. By default it may have 8 for each processor, and glibc keeps
/// freed memory in every one.
pub const SPACE_MALLOC_ARENAS_MAX: u32 = 4;
/// CLI: wait for an answer before a Node is terminated although edits may be lost.
pub const TERMINATE_PROMPT_TIMEOUT_SECONDS: u64 = 60;
/// CLI: search for a revoked Node in one Space, with the time to unlock the root key.
pub const REVOKE_SPACE_CHECK_TIMEOUT_SECONDS: u64 = 60;
/// CLI: wait for an answer before a revoked Node also loses its access to Spaces.
pub const REVOKE_SPACES_PROMPT_TIMEOUT_SECONDS: u64 = 60;
/// CLI: end of a revoked Node's access to one Space, from the first read to the last notice.
pub const REVOKE_SPACE_CHANGE_TIMEOUT_SECONDS: u64 = 300;
/// Steps of one plan of `kleya node provider setup`.
pub const SETUP_STEPS_MAX: usize = 64;
/// CLI: pause before a setup step that is not finished is asked for again.
pub const SETUP_STEP_POLL_SECONDS: u64 = 5;
/// CLI: wait for one setup step in all.
pub const SETUP_STEP_WAIT_SECONDS_MAX: u64 = 1_800;
/// Spaces that the role of the Nodes of one region can reach.
pub const SPACE_GRANTS_MAX: usize = 16;
/// Longest reason in a `NodeFrame` or `CoreFrame`, in characters.
pub const REMOTE_REASON_CHARS_MAX: usize = 200;
/// Node: `kleya-noded` that refuses the revision of a controller waits so long for its end of the
/// session, so that the controller learns the other revision.
pub const NODE_REVISION_REFUSAL_SECONDS: u64 = 3;
/// CLI: wait for a Node to say whether it is ready. Its slowest probe asks systemd for six units,
/// with 5 s for each.
pub const NODE_READY_REPLY_SECONDS_MAX: u64 = 45;
/// CLI: wait for the reason of a Node that no longer takes or sends the data of a request.
pub const NODE_REASON_SECONDS_MAX: u64 = 5;
/// CLI: after a session with a Node was lost, wait for its provider to say what became of the Node.
pub const LOST_NODE_ASKED_SECONDS: u64 = 10;
/// CLI: after a session with a Node has failed, pass on the output of its program until none has
/// arrived for this time.
pub const LOST_OUTPUT_PAUSE_MILLIS: u64 = 500;
/// CLI: `kleya launch` says at least this often why it still waits.
pub const LAUNCH_PROGRESS_SECONDS: u64 = 60;
/// CLI: a command says after this time that it waits for a Node to answer.
pub const NODE_WAIT_HINT_SECONDS: u64 = 3;
/// CLI: paired Nodes that `kleya list` names because the answer of the provider lacks them.
pub const LIST_MISSING_NODES_MAX: usize = 10;

/// `kleya status`: a volume with a smaller share free than this, in percent, and less than
/// [`STATUS_DISK_FREE_BYTES_MIN`] is a problem.
pub const STATUS_DISK_FREE_PERCENT_MIN: u64 = 10;
/// `kleya status`: a volume with more free than this is never a problem (20 GiB).
pub const STATUS_DISK_FREE_BYTES_MIN: u64 = 20 * 1024 * 1024 * 1024;
/// `kleya status`: a smaller share of free memory than this, in percent, is a problem on Linux.
pub const STATUS_MEMORY_FREE_PERCENT_MIN: u64 = 10;
/// `kleya status`: access to a Space that ends sooner than this is a problem (2 h).
pub const STATUS_END_SECONDS: u64 = 7_200;
/// `kleya status`: a Space that has taken in nothing from its bucket for this long, although it
/// looks every 30 s, does not reach it (5 min).
pub const STATUS_BUCKET_SILENT_SECONDS: u64 = 300;
/// `kleya status`: a Space that stores shared changes for this long, and takes in nothing from its
/// bucket meanwhile, may hang (1 h). Until then it may only have much to store.
pub const STATUS_PUBLISHING_SECONDS_MAX: u64 = 3_600;
/// `kleya status`: Spaces of one host that are asked.
pub const STATUS_SPACES_MAX: usize = 16;
/// `kleya status`: names of workspaces in one line. The others are counted.
pub const STATUS_WORKSPACES_SHOWN: usize = 8;
/// CLI: Nodes that one command asks at the same time.
pub const NODES_ASKED_AT_ONCE: usize = 16;
/// CLI: time that one Node has for all answers to one command.
pub const NODES_ASKED_SECONDS: u64 = 15;
/// Time in which a host measures its volumes. What is not there by then is not known.
pub const HEALTH_MEASURE_SECONDS: u64 = 3;

const _: () = assert!(LAUNCH_POLL_INTERVAL_SECONDS <= LAUNCH_WAIT_SECONDS_MAX);
const _: () = assert!(SSH_PROBE_INTERVAL_SECONDS <= SSH_PROBE_TIMEOUT_SECONDS);
const _: () = assert!(AWS_RETRY_BACKOFF_BASE_MS <= AWS_RETRY_BACKOFF_CAP_MS);
const _: () = assert!(USER_DATA_GZIP_BYTES_MAX <= USER_DATA_RAW_BYTES_MAX);
const _: () = assert!(USER_DATA_BASE64_BYTES_MAX >= USER_DATA_RAW_BYTES_MAX);
const _: () = assert!(TAG_KEY_BYTES_MAX > 0 && TAG_VALUE_BYTES_MAX > 0);
const _: () = assert!(HEX_DIGEST_BYTES == 64);
const _: () = assert!(RELEASE_SUMS_BYTES_MAX == 65_536);
const _: () = assert!(CAPABILITY_NAME_BYTES_MAX == 32 && PLUGIN_NAME_BYTES_MAX == 32);
const _: () = assert!(LIBRARY_NAME_BYTES_MAX == 32);
const _: () = assert!(SECRET_NAME_BYTES_MAX == 32);
const _: () = assert!(SECRET_NAME_BYTES_MAX <= PLUGIN_NAME_BYTES_MAX);
const _: () = assert!(SECRET_VARIABLE_BYTES_MAX > "DATABASE_URL".len());
const _: () = assert!(SECRET_BYTES_MAX < IPC_FRAME_BYTES_MAX && PRESETS_MAX <= SECRETS_MAX);
const _: () = assert!(0 < SECRET_COPY_HOURS && SECRET_COPY_HOURS <= SECRET_COPY_HOURS_MAX);
const _: () = assert!(0 < APPROVAL_HOURS && APPROVAL_HOURS <= APPROVAL_HOURS_MAX);
const _: () = assert!(APPROVAL_PROMPT_SECONDS > 0);
const _: () = assert!(DELIVERIES_BYTES_MAX == 67_108_864);
const _: () = assert!(RUN_CREDENTIALS_SECONDS > 0 && RUN_CREDENTIALS_MAX > 0);
const _: () = assert!(RUN_CREDENTIALS_BYTES_MAX > SECRET_BYTES_MAX);
const _: () = assert!(IPC_FRAME_BYTES_MAX == 65_536);
const _: () = assert!(STREAM_COPY_BUF_BYTES == 262_144);
const _: () = assert!(NODE_PROGRAMS_MEMORY_PERCENT >= 50 && NODE_PROGRAMS_MEMORY_PERCENT <= 95);
const _: () = assert!(SESSION_MEMORY_PERCENT >= 50 && SESSION_MEMORY_PERCENT <= 95);
const _: () = assert!(SESSION_MEMORY_BYTES_MIN < SESSION_MEMORY_BYTES_MAX);
const _: () = assert!(SESSION_OOM_SCORE_ADJ >= 1 && SESSION_OOM_SCORE_ADJ <= 1_000);
const _: () = assert!(TERMINATE_PROMPT_TIMEOUT_SECONDS > 0 && TERMINATE_RECHECK_SECONDS > 2);
// AWS asks for "a few minutes".
const _: () = assert!(NODE_RECORD_SETTLE_SECONDS >= 300);
const _: () = assert!(REVOKE_SPACE_CHECK_TIMEOUT_SECONDS > 0);
const _: () = assert!(REVOKE_SPACES_PROMPT_TIMEOUT_SECONDS > 0);
// A change reads what the search has read, and more.
const _: () = assert!(REVOKE_SPACE_CHANGE_TIMEOUT_SECONDS > REVOKE_SPACE_CHECK_TIMEOUT_SECONDS);
const _: () = assert!(STREAM_CLAIM_TTL_SECONDS > 0 && ENROLL_HELPER_TIMEOUT_SECONDS > 0);
// A controller must outwait the probation, or it could not see a rollback.
const _: () = assert!(
    CORE_UPDATE_CONFIRM_SECONDS_MAX
        > CORE_UPDATE_PROBATION_SECONDS + CORE_UPDATE_STARTUP_GRACE_SECONDS
);
const _: () = assert!(
    BINARY_PUSH_EXCHANGE_SECONDS_MAX
        >= BINARY_PUSH_ACCEPT_SECONDS_MAX
            + BINARY_PUSH_BODY_SECONDS_MAX
            + CORE_UPDATE_REVISION_CHECK_SECONDS_MAX
);
const _: () = assert!(
    CORE_UPDATE_POLL_SECONDS > 0 && CORE_UPDATE_POLL_SECONDS < CORE_UPDATE_CONFIRM_SECONDS_MAX
);
const _: () = assert!(UNAUTHENTICATED_RECEIVE_WINDOW_BYTES == 65_536);
const _: () = assert!(CORE_SETUPS_MAX > 0 && CORE_SETUPS_MAX < HANDSHAKING_DIALS_MAX);
const _: () = assert!(UNAUTHENTICATED_BI_STREAMS_MAX > UNAUTHENTICATED_UNI_STREAMS_MAX);
const _: () = assert!(UNAUTHENTICATED_BI_STREAMS_MAX < AUTHENTICATED_STREAMS_MAX);
const _: () = assert!(UNAUTHENTICATED_SESSIONS_MAX > 0);
const _: () = assert!(UNAUTHENTICATED_SESSIONS_MAX <= HANDSHAKING_DIALS_MAX);
const _: () = assert!(ROUTE_KEY_READ_TIMEOUT_SECONDS < SESSION_AUTH_TIMEOUT_SECONDS);
const _: () = assert!(UNAUTHENTICATED_PRUNE_INTERVAL_SECONDS > 0);
const _: () = assert!(UNAUTHENTICATED_PRUNE_INTERVAL_SECONDS < ROUTE_KEY_READ_TIMEOUT_SECONDS);
const _: () = assert!(FAILED_DIALS_PER_SOURCE_MAX as usize > HANDSHAKING_DIALS_MAX);
const _: () = assert!(FAILED_DIALS_PERIOD_SECONDS > SESSION_AUTH_TIMEOUT_SECONDS);
const _: () = assert!(BUS_WRITE_TIMEOUT_SECONDS > SESSION_AUTH_TIMEOUT_SECONDS);
const _: () = assert!(ACCEPT_RETRY_DELAY_MIN_MS > 0);
const _: () = assert!(ACCEPT_RETRY_DELAY_MIN_MS <= ACCEPT_RETRY_DELAY_MAX_MS);
const _: () = assert!(SETUP_STEP_POLL_SECONDS > 0);
const _: () = assert!(SETUP_STEP_WAIT_SECONDS_MAX.is_multiple_of(SETUP_STEP_POLL_SECONDS));
const _: () = assert!(SPACE_GRANTS_MAX < SETUP_STEPS_MAX);
const _: () = assert!(REMOTE_REASON_CHARS_MAX * 4 < IPC_FRAME_BYTES_MAX);
const _: () = assert!(NODE_REVISION_REFUSAL_SECONDS > 0);
const _: () = assert!(NODE_READY_REPLY_SECONDS_MAX < CLOUD_INIT_TIMEOUT_SECONDS);
const _: () = assert!(NODE_REASON_SECONDS_MAX > 0);
const _: () = assert!(LOST_NODE_ASKED_SECONDS > 0);
const _: () = assert!(LOST_OUTPUT_PAUSE_MILLIS > 0);
const _: () = assert!(LOST_OUTPUT_PAUSE_MILLIS < NODE_REASON_SECONDS_MAX * 1_000);
const _: () = assert!(NODE_REASON_SECONDS_MAX < NODE_READY_REPLY_SECONDS_MAX);
const _: () = assert!(LAUNCH_PROGRESS_SECONDS < CLOUD_INIT_TIMEOUT_SECONDS);
const _: () = assert!(NODE_WAIT_HINT_SECONDS < NODE_READY_REPLY_SECONDS_MAX);
const _: () = assert!(LIST_MISSING_NODES_MAX > 0);
const _: () = assert!(STATUS_DISK_FREE_PERCENT_MIN < 100 && STATUS_MEMORY_FREE_PERCENT_MIN < 100);
const _: () = assert!(STATUS_BUCKET_SILENT_SECONDS < STATUS_PUBLISHING_SECONDS_MAX);
const _: () = assert!(STATUS_SPACES_MAX > 0 && STATUS_WORKSPACES_SHOWN > 0);
// Another command finds a place while `kleya status` waits for Nodes that are gone.
const _: () = assert!(NODES_ASKED_AT_ONCE > 0 && NODES_ASKED_AT_ONCE < CORE_SETUPS_MAX);
const _: () = assert!(NODE_WAIT_HINT_SECONDS < NODES_ASKED_SECONDS);
const _: () = assert!(HEALTH_MEASURE_SECONDS < NODES_ASKED_SECONDS);

/// Largest input of a task in bytes. It is sent whole before the task starts.
pub const TASK_INPUT_BYTES_MAX: usize = 1_048_576;
/// Largest record of the command of a task, as JSON, in bytes.
pub const TASK_NOTE_BYTES_MAX: usize = 16_384;
/// Tasks of one Node that run at the same time.
pub const TASKS_RUNNING_MAX: usize = 32;
/// Tasks of one Node that have ended or are lost, and are kept.
pub const TASKS_KEPT_MAX: usize = 64;
/// Days for which a task that has ended or is lost is kept.
pub const TASK_KEEP_DAYS: u64 = 7;
/// Beginning of each stream of a task that is kept, in bytes.
pub const TASK_LOG_HEAD_BYTES: u64 = 1_048_576;
/// One of the two parts of the end of a stream that are kept, in bytes.
pub const TASK_LOG_SEGMENT_BYTES: u64 = 8_388_608;
/// Most that is kept of one stream of a task, and that `kleya` accepts of one that has not to be
/// followed, in bytes.
pub const TASK_LOG_BYTES_MAX: u64 = TASK_LOG_HEAD_BYTES + 2 * TASK_LOG_SEGMENT_BYTES;
/// Time for the start of a task on the Node, until its program runs, in seconds.
pub const TASK_START_SECONDS: u64 = 20;
/// Time between `SIGTERM` and `SIGKILL` for the program of a task, in seconds.
pub const TASK_STOP_GRACE_SECONDS: u64 = 10;
/// Time for which systemd waits for the supervisor of a task that it ends, in seconds.
pub const TASK_UNIT_STOP_SECONDS: u64 = 15;
/// Time for which `kleya` waits for the answer to a request about a task, in seconds.
pub const TASK_ANSWER_SECONDS: u64 = 60;
/// Characters of a program that `kleya task list` shows.
pub const TASK_PROGRAM_CHARS_SHOWN: usize = 60;
/// Space for the fields of a frame beside the record and the program of a task, in bytes.
const TASK_FRAME_REST_BYTES: usize = 8_192;

// The program of a start is the one in the record.
const _: () = assert!(2 * TASK_NOTE_BYTES_MAX + TASK_FRAME_REST_BYTES <= IPC_FRAME_BYTES_MAX);
const _: () = assert!(REMOTE_REASON_CHARS_MAX * 12 < TASK_FRAME_REST_BYTES);
const _: () = assert!(TASK_LOG_BYTES_MAX == 17 << 20);
const _: () = assert!(TASKS_RUNNING_MAX > 0 && TASKS_RUNNING_MAX <= TASKS_KEPT_MAX);
const _: () = assert!(TASK_KEEP_DAYS > 0 && TASK_PROGRAM_CHARS_SHOWN > 1);
const _: () = assert!(TASK_STOP_GRACE_SECONDS < TASK_UNIT_STOP_SECONDS);
const _: () = assert!(TASK_START_SECONDS + TASK_UNIT_STOP_SECONDS < TASK_ANSWER_SECONDS);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_data_limits_are_aws_compatible() {
        assert_eq!(USER_DATA_RAW_BYTES_MAX, 16_384);
        assert_eq!(USER_DATA_GZIP_BYTES_MAX, 16_384);
        assert_eq!(USER_DATA_BASE64_BYTES_MAX, 21_848);
    }

    #[test]
    fn launch_wait_holds_at_least_one_full_interval() {
        assert!(LAUNCH_POLL_INTERVAL_SECONDS > 0);
        assert!(LAUNCH_WAIT_SECONDS_MAX / LAUNCH_POLL_INTERVAL_SECONDS >= 1);
    }
}
