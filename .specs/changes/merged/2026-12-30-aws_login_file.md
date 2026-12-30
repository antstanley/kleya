# Change: Keep the file with the AWS login whole

**Status:** Merged · **Merged:** 2026-12-30 · **Date:** 2026-12-30 · **Owner:** kleya maintainers · **Target:** [`11-credentials-and-sso.md`](../../11-credentials-and-sso.md), [`spaces/specs/06-ipc-and-daemon.md`](../../spaces/specs/06-ipc-and-daemon.md), `kleya-core`, `kleya-auth-aws`, `kleya-node-aws`, `space-s3`

`kleya`, `kleya-node-aws` and `kleya-spaced` will renew an AWS IAM Identity Center login one at a time, so that they no longer damage the file in which it is kept. If another program has damaged the file in the usual way, they repair it. If that is not possible, the message says that the file is damaged, and no longer that there are no credentials.

---

## Motivation

After `aws sso login`, the login is in `~/.aws/sso/cache/<hash>.json`. The AWS CLI and every program with an AWS SDK read that file, and renew the login shortly before it ends by writing the file again. They all do so at about the same time, because they all go by the same end.

An operator had several scripts, `kleya` and `kleya-spaced` at work with one login. One morning the file held a whole JSON object and three more characters. From then on the AWS CLI said that the token was invalid, and `kleya-spaced` said `there are no AWS credentials`. Flushes, launches and scripts stopped as soon as their last credentials ended, until a person had logged in again. The message sent that person looking in the wrong place.

**The cause was reproduced.** The AWS CLI (2.44.8) opens the file, empties it and writes the new text. The AWS SDK for Rust (`aws-types` 1.8.0) does the same. Neither writes another file and renames it. If two programs empty the file and then both write, the end of the longer text stays behind the shorter one. In a trial with invented values, two processes wrote the same file over and over in 300 rounds of 30 ms, one text three characters longer than the other:

| Writers | Rounds that ended with a damaged file | Of these, a whole object and a rest |
|---|---|---|
| Two with the cache class of the AWS CLI | 90 | 90 |
| Two that write like the SDK for Rust | 89 | 89 |
| One of each | 166 | 166 |

Real programs write once an hour and not all the time, so this is rare. But a machine that runs agents all night has many such hours, and one bad moment stops everything.

---

## Affected spec pages

| Page | Change |
|---|---|
| [`11-credentials-and-sso.md`](../../11-credentials-and-sso.md) | New section "The file with the AWS login". "Browser-based login" refers to it |
| [`spaces/specs/06-ipc-and-daemon.md`](../../spaces/specs/06-ipc-and-daemon.md) | A sixth reason why the bucket cannot be used |
| [`08-testing.md`](../../08-testing.md) | A test with several processes |

User documentation in the same delivery: [`docs/troubleshooting.md`](../../../docs/troubleshooting.md) and [`skills/using-kleya/SKILL.md`](../../../skills/using-kleya/SKILL.md).

---

## Proposed changes

### `.specs/11-credentials-and-sso.md` → The file with the AWS login (Add, after "Browser-based login")

> ## The file with the AWS login
>
> `aws sso login` keeps the login in `~/.aws/sso/cache/<hash>.json`. The AWS CLI and every SDK renew it there, and they write the file in place. Two of them at the same moment can leave the end of one text behind the other. This applies to a profile with an `[sso-session]`. A login without one is never renewed, and one that is not there needs no care: without the file, a program takes no lock.
>
> **One at a time.** Before `kleya`, `kleya-node-aws` or `kleya-spaced` asks the SDK for the credentials of such a profile, it reads the file. If that is whole and the login lasts for more than `AWS_LOGIN_RENEW_SECONDS` (600), the SDK will not renew it, and the program takes no lock. Many commands at once therefore do not wait for each other. Otherwise the program takes an exclusive lock on `kleya.lock` in the same directory, reads the file again, and holds the lock until the SDK has answered, unless the login has been renewed meanwhile. The first one renews the login. The next one finds the renewed login in the file and writes nothing. A program waits at most `AWS_LOGIN_LOCK_SECONDS` (5) for the lock and then goes on without it, so that one that hangs does not stop the others. It also goes on without it if the lock file cannot be made, and never creates the directory. In `kleya-node-aws` and `kleya-spaced`, lock, repair and request together may take `AWS_CREDENTIALS_SECONDS` (30).
>
> **Repair.** The AWS CLI and other programs do not know the lock. So a program also takes the lock if the file is damaged, looks at it before it asks the SDK, and again afterwards. If the SDK has failed and the file was repaired or written anew meanwhile, the program asks once more: the SDK can have read the moment in which the file was empty. The file is damaged if it does not hold exactly one JSON object. Then the program waits `AWS_LOGIN_RECHECK_MS` (200), because another one may be writing, and reads it again. If the text is the same as before and begins with a whole object that has `accessToken` and `expiresAt`, the program writes that object to a new file beside it with mode `0600`, syncs it, looks once more that the damaged one has not changed, and renames the new file over it. The new file is `<hash>.<random>.kleya`, so two repairs at once do not meet in one file. If a program was killed before the rename, the next one that repairs this login under the lock removes what it left. One line on stderr or in the log says that this was done. It names the file and nothing of its content.
>
> **Damaged for good.** If the file is still not one JSON object, for example because it is empty or was cut off, nothing is changed. If the SDK then has no credentials, the command fails, says that the file with the AWS login is damaged, names it, and names `aws sso login --sso-session NAME`, which replaces it.
>
> **Bounds.** A file of more than `AWS_LOGIN_BYTES_MAX` (64 KiB), a link and a file of another user are neither read for this nor repaired. The SDK then does what it would have done.

### `.specs/11-credentials-and-sso.md` → Browser-based login (Modify)

Current text:

> Kleya does not initiate device authorization, open a browser, manage its own token cache, or expose a login-specific exit code.

Becomes:

> Kleya does not initiate device authorization, open a browser, manage its own token cache, or expose a login-specific exit code. It only takes care that its programs do not [damage the file](../../11-credentials-and-sso.md#the-file-with-the-aws-login) that the AWS tools share.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → kleya space command mapping (Modify)

Current text:

> An error of the store names one of five reasons (`StoreBarrier`): `the AWS login has expired`, `there are no AWS credentials`, `the clock of this host is wrong`, `the store refuses access`, or `the store cannot be reached`, which also stands for the service that gives the credentials. The first two are followed by what helps.

Becomes:

> An error of the store names one of six reasons (`StoreBarrier`): `the AWS login has expired`, `the file with the AWS login is damaged`, `there are no AWS credentials`, `the clock of this host is wrong`, `the store refuses access`, or `the store cannot be reached`, which also stands for the service that gives the credentials. The first three are followed by what helps. The second names the file, and `kleya-spaced` has already tried to [repair it](../../11-credentials-and-sso.md#the-file-with-the-aws-login).

The same paragraph then says `fails for one of the six` in place of `fails for one of the five`. `needs_login` is true for the new reason, so `kleya status` prints what helps, as for the other two.

### `.specs/08-testing.md` → Regression coverage (Add)

> - Twenty processes that start at once with a login that is good for an hour take no lock. Several processes renew one login that is about to end, with one cache directory and a local server in place of AWS. After each round the file holds one object, and the server was asked once. The same with one more process that writes in place without the lock: after each round, the next Kleya program finds or makes a whole file.

---

## Type changes

None. `StoreBarrier` is a text in an error and not a wire type.

---

## Implementation notes

### What was looked at

- `save_cached_token` in `src/sso/cache.rs` of `aws-config` ends in `write_with_permissions` of `aws-types`, which opens with `truncate(true)` and calls `write_all`. `JSONFileCache.__setitem__` of the AWS CLI opens without truncation, then calls `truncate()` and `write()`. The version of `aws-config` in `Cargo.lock` has to be checked again when this is built. If it replaces the file by then, the lock is still useful for one request instead of many, and the repair because of the AWS CLI.
- `resolve_token` of the SDK reads the file each time its own copy is about to end. A program that waited for the lock therefore sees the login that another one has renewed.
- `aws-config` cannot be given another way to write: `Fs` has only the real file system and fakes for tests.
- `space-s3` takes the credentials from `aws_config::defaults` in [`store.rs`](../../../crates/space-s3/src/store.rs), `kleya-node-aws` in [`client.rs`](../../../crates/kleya-node-aws/src/client.rs), and `kleya-auth-aws` from `SsoCredentialsProvider` in [`lib.rs`](../../../crates/kleya-auth-aws/src/lib.rs). Each can put a provider around that, which locks, looks, asks and looks again.
- `space-s3` enables the `sso` feature only for its tests. The released `kleya-spaced` has it because the programs are built together.

### Shape

- The part without an SDK is in `kleya-core`, which all three use already: the path of the file, the lock, the check and the repair. It has no dependency on AWS. The name of the file is the SHA-1 of the name of the session, as AWS has chosen it. That is a file name and protects nothing.
- `kleya-core` needs a crate for SHA-1. Several versions are in `Cargo.lock` already.
- The home directory is the one that the SDK takes, from the environment first.
- `space-s3` already finds the `[sso-session]` that a profile depends on, also through `source_profile`, in [`login.rs`](../../../crates/space-s3/src/login.rs). `kleya-node-aws` needs the same and must not depend on `space-s3`. So this walk moves to `kleya-core`, as a function that is given a way to look up a key of a profile.
- The limits are in `limits.rs` of `kleya-core`, with the pause between two attempts to take the lock (`AWS_LOGIN_LOCK_POLL_MS`). Assertions: `AWS_LOGIN_RENEW_SECONDS` is more than the 5 minutes before the end at which the SDK renews a login, and `AWS_CREDENTIALS_SECONDS` is more than the time for the lock, the pause before a repair and what the SDK takes for its own attempts (`AWS_SDK_CREDENTIALS_SECONDS`).
- The SDK gives a provider as long as all its attempts can take at worst (`pessimistic_load_timeout` in the lazy identity cache of `aws-smithy-runtime` 1.17.1): 21.6 s with three attempts, and 6.2 s if `AWS_MAX_ATTEMPTS` is 1. Earlier versions gave it 5 s. A program that waited for the lock could be cut off and say `the store cannot be reached`. `space-s3` and `kleya-node-aws` therefore set the time of that cache to `AWS_CREDENTIALS_SECONDS`, for a profile with an `[sso-session]` only. `kleya-auth-aws` asks its provider directly and has no such limit; `kleya` ends it after 32 s.
- `kleya` discards the log of the thread in which it asks for a session login, because the SDK could write secrets there. So `kleya-core` does not log a repair itself, but calls a function of the program that asks.
- The lock is an advisory lock of the operating system, so it ends with its program.

### Pull requests

1. **The lock, the check and the repair**, and the three providers.
2. **The reason `the file with the AWS login is damaged`** in `kleya-spaced`, and the same words in `kleya` and `kleya-node-aws`. `kleya-auth-aws` has one fixed message for every failure today, and gets a second one. `kleya` replaces every message of a session provider by a fixed one too, and lets this one through. No exit code changes.
3. **The same for the cache of `aws login`**, in `kleya-node-aws` and `kleya-spaced`. `kleya` has no session provider that uses such a login. What differs is in the table of [the canonical page](../../11-credentials-and-sso.md#the-file-with-the-aws-login).

A report to the maintainers of both AWS projects, with the trial above, goes beside pull request 1. The operator decides whether it is sent.

### Tests

- The test with several processes. It fails without the lock.
- A whole object and a rest, two whole objects, an empty file, a text that was cut off, an object without `expiresAt`, a file of `AWS_LOGIN_BYTES_MAX`, one byte less and one more, a link, a file that another program changes during the pause and during the repair, a directory without write access.
- A program that holds the lock and hangs: the next one goes on after `AWS_LOGIN_LOCK_SECONDS`.
- A login that ends in `AWS_LOGIN_RENEW_SECONDS`, one second less and one more. A program that waits for the lock for almost its whole time still gets credentials.
- A profile whose `source_profile` names the `[sso-session]`: the same file is found.
- A profile without an `[sso-session]`, with `credential_process`, with keys, and no profile: no lock, and nothing is read.
- No message, log line or `Debug` output has a value of the file.

---

## Merge plan

1. Apply each block to its page, and set the date of that page to that of the merge.
2. Set the status here to `Merged`, add the date, move this file to `merged/`, adjust its links, and move its entry in `.specs/README.md`.

- **Refreshing non-persistent AWS credentials for Spaces**, proposed in pull request 149, makes sure that every build of `kleya-spaced` can renew a login. That is one more reason for the lock. Both change the paragraph "The bucket cannot be used". Whichever is merged second takes the text of the other as its current text: the number and list of reasons come from here, and the list of what helps from there.

---

## Assumptions and open questions

**Assumptions**

- The object at the start of a damaged file is a login that AWS has issued, because each program writes only what it was given. If it has ended already, the SDK renews it or asks for a new login as usual.
- The AWS CLI and other SDKs go on writing in place.
- A program that has the damaged file open while it is replaced writes into the old one, and its renewed login is lost. The check just before the rename leaves only a moment for that. The worst case is that a person logs in again, as today.

**Decisions**

- *A lock among Kleya's programs, and a repair for the rest.* **The lock alone does not help against the AWS CLI, and the repair alone leaves moments in which a program reads a damaged file.** A lock that the AWS CLI respects does not exist.
- *The lock beside the file.* **In the cache directory of the AWS tools, not in a directory of Kleya.** Every program that uses this file then finds the same lock, whichever user or environment it was started with. The lock file is empty. The AWS CLI looks at every file there when it logs out, and leaves alone what is not JSON.
- *Repair a file of another tool.* **Only one kind of damage, and only with what is already in the file.** The alternative is that everything on the machine waits until a person logs in, although a good login is there. No program can use a damaged file, so nothing is taken from anybody.
- *No renewal ahead of time.* **Kleya has no program that keeps the login fresh.** The operator did that as a makeshift, and it worked, because one program was always first. It would need a daemon with access to the operator's login, which Kleya avoids.
- *No cache of its own.* **The file of the AWS tools stays the only one.** A second copy would have to be kept secret and up to date too.
- *A lock only for a login that ends soon.* **A command that starts takes no lock as long as the login is good.** `kleya` and `kleya-node-aws` run once per command, so a lock for each would put the launches of many Nodes in a row for nothing.
- *Go on without the lock after five seconds.* **A lock must not become a new way to stop everything.** The worst case is then what happens today.
- *The same for `aws login`.* **Yes: the lock, the check and the repair also cover its cache, as a third pull request after the first two.** Its file, in `~/.aws/login/cache`, is written in place by the SDK (`src/login/cache.rs` of `aws-config` 1.14.0) and by the AWS CLI (2.38.0) too. `kleya-node-aws` can use it, and `kleya-spaced` if it was built together with that program or once pull request 149 is built. The file has another form (`accessToken` is an object), and nobody has reported a damaged one. The model of the service calls the renewal idempotent, so a `refreshToken` can be used more than once.

**Open questions**

- (None at this stage.)
