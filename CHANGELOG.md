# Changelog

## Unreleased

### Breaking changes

- **`kleya library status` also shows this machine,** as its first row. In `--json`, each item now has `place` (`machine`, `project` or `node`) and `path`, and `node` is `null` except for a Node. A script that expects a Node in every item has to look at `place`, or name its Nodes with `--node`.
- **Update all hosts of a Space together, and the machine with the root key first.** This version stores shared data of format 2. Once a host with it was mounted or attached, a `kleya-spaced` of `v0.1.0-rc.9` or older gets no new access to the Space, and `kleya` says how to update it. One that is still mounted does not notice the change and can damage shared branches. An older `kleya` cannot read the answers of a new `kleya-spaced`, shows a host with one as `unreadable` in `kleya space members`, and refuses to change the keys. [Update the hosts of a Space](docs/spaces.md#update-the-hosts-of-a-space)

### Nodes

- **`kleya status` shows how full each Node is:** its disk, its memory, its load and how many programs run there. A Node whose disk or memory is nearly full, or that is not ready, is a problem at the top, with what helps. Before, these columns were `-` for Nodes. In `--json`, a Node has `health` now, and `problems` can have the kind `not-ready`. Update your Nodes with `kleya node update`, because one of another version does not say this. See [See how all Nodes are](docs/nodes.md#see-how-all-nodes-are).
- **`kleya launch --instance-type c7i.large` works without a setting for the image.** If you have set neither `ami_alias` nor `ami_id`, the image is the one for the architecture of the instance type. If you have set one that does not fit, the launch exits `2`, says which setting it is, and starts nothing. Before, AWS refused it with exit `70`. The same holds for `--dry-run`, and for a launch without binaries for the architecture.
- **A spot Node that AWS took back is named as such.** If a command loses its connection to a Node, `kleya` asks the provider once what became of it, and the message says that the Node was stopped or terminated, and whether its spot capacity was taken back. Update `kleya` together with `kleya-node-aws`: an older `kleya` cannot read an answer about such a Node.
- **The hint for a Node that does not answer names its provider**, as in `kleya list --provider aws`. Without `default_provider` in the configuration, the command as printed before did not work.
- **The help of `kleya launch --wait-bootstrap` says that the option changes nothing:** a launch with `--enrollment secret` waits until the Node is ready anyway, and one with `fingerprint` never does.
- **A launch says `the Node is still booting`** while the Node has not connected yet. Before, it said `no connection with the Node was reached in time`, which looked like an error in each launch that worked. If the Node never connects, the message at the end still has the reason.
- **New Nodes get `jj` 0.48.0**, the version that Kleya is tested with. Before, a Node had whatever was newest on the day of its launch. On your own machine, your package manager decides as before.
- **A command that cannot finish an interrupted launch says why.** If your cloud provider gives no access, the message names the cause and what to repeat, `--profile` and `--region` of the launch. Before, it said `unauthorized on kleyad bus`. Long messages of a provider now keep their end, where the cause is.

### Spaces

- **A host that is too old for a Space stops before it damages shared data.** A Space now records the format of what its hosts share. From this version on, a host with an older Kleya notices that, keeps your edits and commits, goes on with its own workspaces, and names the commands that update it. `kleya space status` says `state=outdated`, `kleya status` shows one problem, and `gc`, `recover`, `revoke` and `rotate-keys` of an outdated `kleya` change nothing.
- **`kleya space members` shows the build and format of the `kleya-spaced` of every host,** and `outdated` behind one that is too old for the Space. `--json` has the new fields `revision`, `format` and `outdated`.
- **The work of other hosts is at `refs/space/<ws>/<branch>`**, and no longer at `refs/remotes/space/`. Git still takes the short name, as in `git merge space/agent-1/feature`. List them with `git for-each-ref refs/space`, because `git branch -r` no longer does. `jj` does not import them any more, so they do not fill its operation log and make no commit immutable. For `jj`, make a branch first: `git branch <name> space/agent-1/feature`. The bookmarks `<ws>/<branch>@space` are gone, and scripts that name them have to change. Kleya moves the refs when a newer version mounts the Space, and `jj` hides no commit because of that. The old refs go once you have attached a workspace that uses `jj`, or at once in a Space without `jj`. If you have set `git.abandon-unreachable-commits` to `true` in a repository, they stay. Do not go back to an older version on a host with access to the whole Space: it would share `refs/space/` as your own work.
- **A message that asks for `kleya space attach` no longer hides that it replaces the last grant.** After an attach that leaves out a workspace, the hint is the whole command, with the `--ws` of the last grant too, if Kleya could verify that grant. It never suggests `--shared-write`. Everywhere else it says that every `--ws` has to be repeated. Before, whoever typed the command as printed took the other workspaces away from the Node.
- **`jj` signs your commits in `kleya space exec`**, with the key of the workspace, when you push them. Until then they are unsigned. A commit gets a new ID when it is signed, and `jj sign` signs work that is never pushed. Your own settings of `jj` stay, except those for signing. See [Signing with `jj`](docs/spaces.md#signing-with-jj).
- **An empty workspace says how to begin.** A new workspace is an empty directory, in which `git` and `jj` find no repository. `kleya space mount --ws`, `ws attach`, `attach`, `launch --space` and `node harness --space` now say so on stderr, with the command that helps.
- **`kleya space ws attach <NAME> <WS> --from <REVISION>`** checks out a branch or commit in an empty workspace, ready for `jj`. [Begin with `jj`](docs/spaces.md#begin-with-jj) shows every line from a new Space to the first commit. It never removes or replaces a file of yours, also if it fails.
- **`kleya space status` warns about a workspace with a repository of its own**, whose commits no other host sees. [Bring them over](docs/troubleshooting.md#a-workspace-has-a-repository-of-its-own). `--json` has the new field `checkouts`.
- **Kleya names the files that lack something a program wrote.** If a disk is full or a workspace has become read-only, the system may tell a program that its write was fine before Kleya refuses it. `kleya space ws flush`, `ws release`, `unmount` and `quarantine restore` now name each file with the reason and exit `74` once, and a file of another workspace no longer makes a flush fail. Before, the message named nothing. `kleya space status` and `kleya status` show such files until they are deleted, replaced or emptied, and `status --json` has the new fields `refused_writes` and `refused_writes_left_out`. See [what to do](docs/troubleshooting.md#lack-something-that-programs-have-written-exit-74). Update `kleya` together with `kleya-spaced`: an older `kleya` cannot read the status of a Space that has such files.
- **`kleya space verify-commit` exits `1` if a commit is not verified,** as the docs always said, and prints `verified=false` with the reason. This covers a commit that is not signed, was not signed in this Space, or whose signature does not count, for example after a revocation. Before, it ended with `2`, `3`, `74` or another code and an error such as `instance not found: name=not found: 'gpgsig header'`. `--json` has `reason` too. If the commit does not exist, it still exits `3`, and if the bucket does not answer, `74`. Update `kleya` and `kleya-spaced` together.
- **`kleya space exec` no longer calls an author invented that you gave to one program**, for example with `kleya node harness --space work --preset git`. The note comes only if the program gets an invented name or email, for the author or the committer.
- **If `kleya` and the `kleya-spaced` of a Space do not understand each other, the error names both builds** and the commands that help. Before, after `kleya update` with a mounted Space, a command could fail with `invalid SpaceIpcRequest JSON: unknown variant ...` or `kleya-spaced sent an invalid SpaceIpcResponse`. This also works with a daemon that runs already, and for a Space on a Node. From a Mac to a Node with Linux, the commands let the Node download the new version. The exit code is `74`, where the first of the two had `2`. See [Troubleshooting](docs/troubleshooting.md#kleya-spaced-of-space--is-of-build--exit-74).
- **A command about a Space that is not mounted here says so,** with the name of the Space and `kleya space mount`. Before, `kleya space status` of an unknown Space printed only `No such file or directory (os error 2)`. The exit code is still `74`.
- **A bucket that does not exist is an error for every command.** Reading one record of a Space from such a bucket looked as if only that record were missing, so a check could call a good commit not verified.
- **A `kleya-spaced` that a signal ended is named as such.** Before, `kleya` said that the worker had sent an invalid response. On a Mac, the message after `SIGKILL` also says how to replace a program that was copied over an older one.
- **`kleya space init --help` says which key stores `init` refuses.** Before, it said that `--key-store op` needs `--key-selector`, and `init` then refused `op` all the same. It now refuses `op` at once and says what to do.
- **Prefetch no longer asks twice for a chunk that is on its way.** Sometimes a request was made for a chunk that another request already brought. It was then dropped, and up to 64 small chunks that it was to bring as well were asked for one by one.
- **`kleya space exec` says which signal ended your program.** It now exits with 128 and the number of the signal, as a shell does, for example `137` for `SIGKILL`. Before, it was always `1`.
- **`kleya space exec` leaves the terminal to your shell.** If a program in the background had to be stopped, `kleya` took the terminal from the shell, which then hung. Ctrl-C in a program also no longer prints `SIGINT received; cancelling outstanding work`.

### Credentials

- **Kleya's programs no longer damage your AWS login.** The AWS CLI and every AWS SDK renew the login of `aws sso login` or `aws login` in one shared file, and two at the same moment could leave it unreadable. `kleya`, `kleya-node-aws` and `kleya-spaced` now take turns, and repair the file if another program has damaged it and the login is still in it. Update them together.
- **A damaged AWS login is named as such.** If the file cannot be repaired, the message is `the file with the AWS login is damaged`, with the command that helps. Before, `kleya-spaced` said `there are no AWS credentials`. See [Troubleshooting](docs/troubleshooting.md#the-file-with-the-aws-login-is-damaged).
- **A Space says `there are no AWS credentials` after `aws logout`,** and names `aws login --profile <NAME>`. Before, it only said that a file could not be read.
- **`kleya creds approve` says what hides a stored secret.** If a plugin `kleya-auth-<name>` or a binding in `[credentials]` supplies the credential, the message names it and where it is, and says what to do to use the stored secret. `kleya creds store` and `status` say the same. Which of them is used has not changed.
- **A proposed `kleya creds` command has your options**, such as `--config`, like those of the other commands. Before, `kleya creds approve` could look at another configuration than the command that asked for it.

- **A daemon no longer keeps your secrets.** `kleya` started `kleyad` and `kleya-spaced` with all variables of your shell or program, also with a secret from `--preset`, and they kept it after its end. They now get [a short list](docs/configuration.md#what-the-daemons-get), with your settings and your login for AWS. **After the update, run `kleya daemon stop`, and unmount and mount your Spaces once.** Two things can need a change: a `credential_process` in your AWS profile that reads another variable or is installed in a project, whose profile the error of the Space then names, and a provider plugin of your own that reads its login from a variable to seal an enrollment.
- **`kleya-noded` wipes its heap memory when it is freed.** Before, copies of a secret stayed there that it had made to read it or to start a program.

### Library

- **`kleya status` says when the credentials for the MCP servers of a Library end** on a Node, from two hours before. Before, only `kleya library status` showed the time, and after the end the servers just had no login. The kind of the problem in `--json` is `credentials-end`. See [Send credentials to a Node](docs/library.md#send-credentials-to-a-node).
- **MCP servers on a Node get their credentials.** `kleya library creds sync team --node dev` sends what the servers of an attached Library name, such as a token that you stored with `kleya creds store`. It lists each server with its URL or command and asks before it sends. The Node keeps the values in memory, for 24 hours or `--ttl-hours`, and gives them to what you start with `kleya node harness`, `kleya node terminal` and `kleya connect`. `kleya library creds revoke --node dev` wipes them. Update the Node first. See [Send credentials to a Node](docs/library.md#send-credentials-to-a-node).
- **Approve the servers of a Library in advance.** `kleya creds approve docs --library team` lets `kleya library creds sync` send a stored secret for some hours with nobody at the terminal, for example to a Node that a script has launched. It holds only for the servers that the Library has now: if a server changes, there or on the Node, or another one gets the secret, Kleya asks again. A secret is approved either for servers or for programs. `kleya creds status` names the servers. An older `kleya` does not use such an approval and says so. See [Approve servers in advance](docs/library.md#approve-servers-in-advance).
- **The list of deliveries has these secrets too**, with variables that begin with `KLEYA_MCP_`. An older `kleya` cannot read such a line and then says that the list is not complete.
- **MCP servers on your own machine get their secrets.** `kleya library use` asks once whether a server with a `command` may get a secret that you stored with `kleya creds store`. From then on the server gets it whenever Claude Code, Codex or another agent starts it, and no file has it. Kleya asks again if the server changes. `kleya library run` also gives Claude Code and OpenCode 1 credentials in headers and from `github` and the like, and asks each time. Without a terminal, both exit `10`. A server with a secret starts in an empty directory, so that a project that you have cloned cannot take its place. See [Credentials on this machine](docs/library.md#credentials-on-this-machine).
- **Use a Library on your own machine.** `kleya library use team` gives its skills and MCP servers to the coding agents on the machine where you run it, without a Node, a daemon or a cloud account. `kleya library use --none` takes them away and puts your configuration files back byte for byte. `--harness` picks some of the agents, `--follow-links` allows settings that are linked into a repository, and `kleya library status --here` shows what is in use. See [Use it on this machine](docs/library.md#use-it-on-this-machine).
- **Use a Library in one project only.** `kleya library use data --project` gives the Library to the agents that you start in this project, in addition to the one of your machine, so two projects can have different tools. Kleya only adds files, hides each from Git and `jj` with a `.gitignore`, and refuses a place that a commit of the repository ever had. `kleya library use --none --project` takes them away. See [Use it in one project](docs/library.md#use-it-in-one-project).
- **Use a Library for one session only.** `kleya library run data -- claude` starts Claude Code, OpenCode 1 or Codex with a Library that nothing else gets. Kleya writes no file into the project or your settings, so this also works in a Space. Codex gets the servers only, and needs `--without-skills` for a Library with skills. See [Use it for one session](docs/library.md#use-it-for-one-session).
- **`kleya library use`, `attach` and `status` warn of an `mcp.json` that Kiro can ignore.** With one comment, trailing comma or byte order mark in it, Kiro without a terminal starts none of the servers and says nothing. The warning names the file and what to do. In `--json`, `report` has it in `loose_files`. Update `kleya` and the Node together.
- **Kiro CLI is checked with a login.** Kiro CLI 3.14.0 on macOS, with both of its engines, reads the servers and skills of a Library, gets every value as you wrote it, and leaves your settings as they were. Nothing changes in what Kleya writes.
- **A plugin may bring its entry for a marketplace.** A directory such as `.agents/` that only has a `marketplace.json` is left out of the package and no longer needs `omit = ["extensions"]`. If something else in it is refused, the message names the file.
- **The Library Guide says what to look out for.** In a run without a terminal, Kiro also asks before it reads a skill, so allow the skills as well as the servers. Its V2 engine, which such a run uses by default, ignores all of `mcp.json` for one comment or trailing comma. `127.0.0.1` works in a `url` like `localhost`. See [Kiro](docs/library.md#kiro) and [Sessions without a terminal](docs/library.md#sessions-without-a-terminal).

### Agent skill

- **Your coding agent can update Kleya.** The skill `using-kleya` has the whole procedure: what to ask you, what to save before, the order of your machine, Spaces and Nodes, a Linux Node from a Mac, and what to do if a step fails.
- **The commands that check a download by hand work.** They used an option that `b3sum` does not have.

### Fixed: Spaces

- **On a Mac, `jj` no longer adds files such as `._README.md`** to your commits. macOS keeps extended attributes in them. `jj` now leaves out what `repo/.git/info/exclude` names, as Git does, in every workspace and from the first command on. Unmount a Space and mount it again after the update. Commits that have such files already stay as they are: [take the files out](docs/troubleshooting.md#files-_name-are-in-a-commit).
- A branch of another host that waits for a large file stays where it was. Before, it disappeared until the file was there if `git gc` or `git pack-refs` had run in the Space.
- **Tags and remote-tracking refs such as `origin/main` follow a workspace to its next host.** Before, a bookmark that you had pushed with `jj`, or a tag, was deleted in `jj` after the move. No other host sees them. If the next host has another tag of the same name, both are kept. **Update all hosts of a Space:** one with an earlier version still leaves them behind. See [Commits of other hosts](docs/spaces.md#commits-of-other-hosts).
- `git fsck` no longer says `missing tree 4b825dc6…` on a host that has taken over a workspace with a `jj` repository. No file of yours was missing.
- The operations of `jj` arrive together with the branches and tags that they name, also if `kleya-spaced` is killed meanwhile.
- **A cleanup with `jj util gc` on one host no longer takes commits from others.** Before, it deleted the refs that protect commits of `jj` on every host with access to the whole Space, and a `git gc --prune=now` there could then delete the commit that a workspace was at. `jj` stopped with `Object … not found`. A ref that a cleanup has deleted stays with the other hosts now, and comes back where it was deleted as soon as operations arrive that may need it. Update all hosts: one with an earlier version still deletes them on others that have not been updated.
- New operations of `jj` from other hosts wait while a shared branch or tag cannot be changed on this host, because Git has locked it or commits are missing. Before, `jj` could move the bookmark back. `kleya space status` [names a lock](docs/troubleshooting.md#the-shared--is-not-applied-because-a-git-command-has-locked-it) that a killed Git command has left.
- Commits are stored after `jj bookmark delete` of a bookmark that was pushed. Before, a host that is limited to workspaces stored none until the bookmark was deleted on the remote too, and `ws release` failed with `jj printed no bookmark`.
- A host that loses its access to the whole Space keeps the branches of a workspace that it had from a limited host. Before, it dropped them, and the next host took them for deleted.
- `kleya space quarantine delete --yes` stops if a tag of the quarantine would be lost, and names it with its object. Before, a commit that only a tag led to was deleted without a word.
- A workspace comes to a local copy (`--copy`) also if two of its branches or tags differ only in case and the disk ignores that. Before, the takeover failed each time. One of the two gets a name below `space-diverged/`, and the next host has it under its own name again.
- A local copy (`--copy`) no longer stores unchanged files as edits of yours if `kleya-spaced` has too many files open. The pass fails instead, and the next one tries again.
- Taking over a workspace no longer hangs or fails if a branch, such as `space-diverged`, has the name of the directory in which a second value of a branch is kept.
- **New hosts of a Space get all branches again.** Once a Space had many commits, `kleya` could list a Git pack in a way that hosts which joined later did not find it. They showed no branches at all, and every host said `clean`. Your data was in the bucket all the time. This heals by itself: a new host finds such a pack, and after the update a host with access to the whole Space lists it again for older ones. Unmount the Space and mount it again after the update.
- **A host publishes what the shared data lacks.** If the host has commits that a shared branch needs and that are not in the bucket, it stores them, and says `unpublished=repo/` until that is done.
- **`kleya space status` says `state=incomplete`** in place of `clean` if commits of shared branches are missing on this host, and what to do. `last_applied` stays at the time when everything was there, and `kleya status` reports a problem after five minutes. A script that waits for `clean` should end at `incomplete` too, because nothing of this host waits then. An older `kleya` cannot read the new state, so update your own machine before the Nodes. See [Troubleshooting](docs/troubleshooting.md#commits-of--are-missing-here-and-in-the-shared-data).
- **`kleya-spaced` finds the `jj` in `~/.local/bin` and `~/.cargo/bin` for everything it does,** also when a service manager starts it, as on a Node. Before, it found it there for one setting only, and bookmarks and operations of `jj` did not reach the branches of other hosts. It passes over a directory of the Space itself and one that other users can write to, and `kleya space status` names it.
- **`kleya-spaced` runs no `git` or `jj` of a project.** If you mounted a Space from `npm run` or with `direnv`, it ran the `git` in a directory of that project again and again. It now passes over programs in a project, and those that other users can replace, and uses the next one in your `PATH`. If there is none, `kleya space status` says why. One from your system, Homebrew, mise or nix, or in `~/.local/bin`, works as before. See [Troubleshooting](docs/troubleshooting.md#git-is-not-used-or-git-is-not-installed).
- A copy of a diverged branch whose commits are missing no longer keeps other branches from moving.
- **`kleya space attach --copy` names the commands that help** if the `kleya-spaced` on the Node is too old for local copies. Before, it named `kleya node update`, which does not replace that program.
- **`kleya space attach` and `mount` say why the `kleya-spaced` of a Space gives no keys for a grant**, with the exit code for that reason. Before, they said only `expected EnrollInfo response from kleya-spaced`.

### Fixed: Nodes

- **Two `kleya-noded` with the same home directory no longer change its Library at the same time.** `kleya-noded` now locks the home directory for `kleya library attach`, `detach` and `status`, and waits up to five seconds for others. Other commands do not wait. If it cannot get the lock, [repeat the command](docs/troubleshooting.md#kleya-library-attach-or-detach-is-refused-exit-2).
- **A program names its commit again after `cargo mutants`.** If a copy of the sources was built with the same `CARGO_TARGET_DIR`, the next build named only the package version, and `kleya` refused to work with its own daemons.
- **A readiness command that hangs leaves no process on the Node.** `kleya-noded` ended only the command itself after its time limit, and not what a shell had started for it, so each question to the Node left another process there. It ends all of them now.

## v0.1.0-rc.9

This release brings the [Library](docs/library.md): skills and MCP servers for all your coding agents, written down once. It also prepares your AWS account with one command, gives programs on Nodes your stored secrets, and makes installs and builds in a Space faster.

### Before you update

**Read this first if you have set `XDG_STATE_HOME`.** The variable no longer moves the local store of a Space. `store_dir` in `config.toml` does. If you have set it for `kleya`, also in a shell function or alias:

1. Before the update, run `kleya space unmount <name> --offline` for each Space, with the variable set as usual.
2. After the update and **before the first mount**, add these lines to `~/.config/kleya/config.toml`, with the value of the variable in place of `/Volumes/usb/state`:

   ```toml
   [spaces]
   store_dir = "/Volumes/usb/state/kleya/spaces"
   ```

3. Run `kleya space mount <name>`. It goes on with the store where it is.

If you mount without the line, and `kleya` sees the variable, it stops and shows the line. If it does not see the variable, it makes a new store and prints where. Your old store is not touched. To use it, unmount the Space without `--offline`, add the line, and mount again. Edits in it that were not in the bucket are then in quarantine, and [`kleya space quarantine restore`](docs/spaces.md#getting-edits-back-from-a-quarantine) brings them back.

**Then update in this order:**

1. Run `kleya update` on your own machine. It replaces all programs of Kleya there. If you install them by hand, replace `kleya` before `kleya-spaced`, and `kleya` together with `kleya-node-aws`. Versions that do not fit together fail with exit `74`, or refuse a launch.
2. Update **all hosts of a Space together**, and unmount the Space and mount it again on each. Each host protects only itself from the faults that this release corrects.
3. Run `kleya node update <name>` for each Node. If it has Spaces, also run `kleya cap update spaces --node <name>`, and then close and attach each Space there. From a Mac to a Node with Linux, `cap update` is refused: launch the Node again. [Update Kleya](docs/getting-started.md#6-update-kleya) shows the commands. Neither command replaces `kleya` on the Node, so launch a Node again if you want to use `--preset` together with `--space` on it.

### Breaking changes

- **Your own KMS key and IAM profile move to the configuration.** `KLEYA_AWS_ENROLLMENT_KEY_ARN` and `KLEYA_AWS_ENROLLMENT_PROFILE_ARN` have no effect any more. Set `enrollment_key_arn` and `instance_profile_arn` in [`[providers.aws]`](docs/aws-setup.md#without-setup) to the same values, or run `kleya node provider setup aws`. Otherwise `kleya launch` exits `2`.
- **Remove `[providers.aws.artifacts]` from your configuration.** A Node now gets the programs of the release of your `kleya` by itself. An old table still wins, and a Node with programs of another version is refused. See [Binaries on first boot](docs/nodes.md#binaries-on-first-boot).
- **Packages and build files of a Space are no longer encrypted.** For programs in `kleya space exec`, pnpm, uv and Cargo keep them on the disk of the host, and Kleya deletes them at the unmount. The next install deletes a `node_modules/` or `.venv` that is in the mount, and `target/*/deps` and `target/*/build` are no longer there. `kleya space exec --no-host-files` or `host_files` keeps everything in the mount. Read [what you should know](docs/spaces.md#packages-and-build-files-outside-the-mount) first.
- **`kleya launch` refuses a name that is taken**, with exit `2`. Before, the name moved to the new Node without a word. `kleya node enroll` refuses a handle that is paired with another machine. See [Names of Nodes](docs/cli-reference.md#names-of-nodes).
- **A command takes only the ID or the exact name of a Node.** On AWS, `kleya terminate 'dev*'` ended the Node `devbox`. `*` and `?` now stand for themselves. On AWS, `--name` cannot look like the ID of an instance, such as `i-0abc`.
- **Finder tags and other extended attributes of macOS stay on the Mac.** They no longer move with a workspace or through `shared/`, and unmounting the Space deletes them. Those that are already stored disappear from the other hosts. See [Extended attributes on macOS](docs/spaces.md#extended-attributes-on-macos).
- **`kleya space init` never replaces a Space**, and needs `kleya-spaced` on your machine. It refuses a name that this machine has and a prefix that is in use. If it does not finish, [run the same command again](docs/troubleshooting.md#init-did-not-finish-exit-74-or-2).

**For scripts:**

- New Nodes have no `nvm`. A job or script that calls it fails there. Use `mise use -g node@22` to choose another version of Node.js.
- `kleya terminate` prints `terminated: id=<id> name=<name>`, or `gone: id=<id> name=<name>`, in place of `terminated <id>`. Also with `--yes`, it first asks the provider about the Node, and fails if there is no answer.
- `kleya launch` prints `ready: id=<id> name=<name>` as soon as the Node is ready, or `running: …` if it does not wait. The line `connect with: …` repeats the `--config`, `--profile` and `--region` that you gave.
- `kleya list` has more columns: backend, size, market, start and end. Use `--json` for a stable form. An instance that shuts down is `Terminating`, and no longer `Stopping`.
- Ctrl-C ends more commands with `130`, among them `kleya space mount` and the question of `kleya space recover`, which exited `10`. `kleya space attach` and `kleya space creds` keep `10`.
- New [exit codes](docs/cli-reference.md#exit-codes): `71` for no room at the provider, `72` for a quota, and `77` for a program that failed because memory ran out.
- If you have written a provider plugin: `node-provider/v1` now wants a list of backends, and `kleya launch` starts nothing with a plugin that has none. See the [wire contract](docs/nodes.md#wire-contract).

### New: Library

- **One definition of skills, MCP servers and plugins for all your coding agents.** `kleya library check` checks it, `attach` puts it on your Nodes, and `status` shows what is out of date. It works for Claude Code, Codex, OpenCode, Grok Build, Antigravity CLI, Kiro CLI and OMP, and leaves your own settings alone. See the [Library Guide](docs/library.md).
- **Attach it at launch** with `kleya launch --library team`, or for every launch with `default_library`. It is checked before anything starts. See [Attach it at launch](docs/library.md#attach-it-at-launch).

### New: Nodes

- **`kleya status` shows how your machine and all Nodes are.** Problems come first, each with what helps. It needs no cloud login. See [See how all Nodes are](docs/nodes.md#see-how-all-nodes-are).
- **A launch says what it waits for**, and ends at once with the reason if the first boot fails (exit `8`). `--ignore-readiness` lets you look at such a Node. See [A Node that is not ready](docs/nodes.md#a-node-that-is-not-ready).
- **Choose the size of the disk** with `--disk`, or `disk_gib` in the configuration. The default is now 100 GiB. Before, the disk was as large as the AMI, which is usually much smaller, so the disk of a new Node now costs more. See [Disk size](docs/nodes.md#disk-size).
- **A session that needs too much memory no longer takes the others down.** On newly launched Nodes each session has a limit, and `--memory` sets another. [Older Nodes](docs/nodes.md#nodes-that-you-set-up-or-launched-earlier) need two systemd files for it. See [Memory](docs/nodes.md#memory).
- **`kleya terminate` finishes a Node that is gone**, for example a spot instance that AWS took back. It removes the record on your machine, and the name is free again. See [`kleya terminate`](docs/cli-reference.md#kleya-terminate).
- **New Nodes have Codex** beside Claude Code. If a program is missing on a Node, the error names it and where Kleya looked.
- **`node`, `npm` and `npx` work on new Nodes in every program**, also in `kleya node exec`, `kleya node harness` and for the MCP servers of a Library. New Nodes get Node.js from [mise](https://mise.jdx.dev), and a repository can choose its own version. If Node.js cannot be installed, the Node becomes ready without it. For a Node that you already have, [run two commands](docs/troubleshooting.md#program--not-found-in--exit-74). See [Programs on a Node](docs/nodes.md#interactive-exec-harness-and-connect).
- **`kleya` works on a Node.** Programs there find the daemons by themselves, so `kleya node exec dev -- kleya cap list` shows what runs on `dev`.
- **`kleya launch --backend` chooses how a provider runs a Node.** AWS has one backend so far, `ec2`, so nothing changes for you yet.

### New: AWS

- **One command prepares your account.** `kleya node provider setup aws` makes the KMS key and the IAM role with which a Node pairs. With `--space` it also makes a bucket for Spaces. It shows a plan and asks first. See [AWS Setup](docs/aws-setup.md).
- **`kleya node provider teardown aws` removes it again.** It refuses while Nodes are left, keeps the key and the bucket unless you name them, and prints the command that brings everything back. See [Remove everything](docs/aws-setup.md#remove-everything).
- **Pin the account** with `account_id` in `[providers.aws]`. Every command then refuses to work in another one. See [Pin the account](docs/aws-setup.md#pin-the-account).
- **`kleya launch` starts nothing if AWS does not say which account your login belongs to**, and exits `70`. See [Troubleshooting](docs/troubleshooting.md#nothing-was-started-because-aws-did-not-say-to-which-account-exit-70).
- **Kleya tags the disk, the network interface and the spot request** of a Node too, and not only the instance.

### New: credentials

- **Store a secret once on your own machine, and give it to a program on a Node**, for example `kleya node harness dev --pty --preset agent -- claude`. `kleya creds store` keeps it, and Kleya asks before it sends it. `kleya creds status` lists the Nodes that got it. See [Stored secrets](docs/credentials.md#stored-secrets).
- **Approve secrets in advance** with `kleya creds approve agent`, for 12 hours or up to 168. A script or an agent can then replace a Node while you are away. See [Approving secrets in advance](docs/credentials.md#approving-secrets-in-advance), also for what this does not protect against.

### New: Spaces

- **`pnpm install` and `uv sync` take seconds in a Space, and `cargo build` is faster.** You need pnpm 11.23, uv 0.11.25 or Cargo 1.91, or a later version. See [Packages and build files outside the mount](docs/spaces.md#packages-and-build-files-outside-the-mount), and the breaking change above.
- **A checkout of many files is faster.** Git writes 16 files at a time. On a Mac, `git worktree add` of 703 files took 7.9 instead of 22.5 seconds. See [Workspaces](docs/spaces.md#workspaces-jj-workspaces--git-worktrees).
- **Choose the disk for the local store of a Space** with `store_dir`, and move a store with `kleya space store move`. See [Put the local store on another disk](docs/spaces.md#put-the-local-store-on-another-disk).
- **Commits have your name.** `kleya space init` takes the author from your Git settings, or from `--author-name` and `--author-email`. See [Author of commits](docs/spaces.md#author-of-commits).
- **Git signs commits in `kleya space exec` without another program.** You no longer need a `kleya-space-sign-commit` on your `PATH`.
- **`kleya node harness --space` starts the agent in its workspace**, with the credentials and the author of the Space. So does `kleya launch --space --connect`. See [Programs in a workspace](docs/spaces.md#programs-in-a-workspace).
- **Edits in quarantine are named** when you mount or attach a Space, with the commands that [bring them back](docs/spaces.md#getting-edits-back-from-a-quarantine). A restore is faster and says how far it is.
- **Preview: a Space on a Linux machine that cannot mount**, such as a container. `--copy` keeps a workspace as ordinary files that are not encrypted. It is for tests: `jj` and `shared/` do not work there yet. See [A Node that cannot mount](docs/spaces.md#a-node-that-cannot-mount-a-local-copy).

### Fixed: Spaces

- **Files no longer disappear from a workspace when you use `jj`.** `jj` hid commits and removed their files when a branch was gone, for example because another host had deleted it. Commits of deleted branches now stay visible until you run `jj abandon`. See [Using `jj` in a Space](docs/spaces.md#using-jj-in-a-space), and [how to get back what was hidden before](docs/troubleshooting.md#jj-may-hide-commits-or-files-disappeared-after-a-jj-command).
- `kleya space ws flush` and `ws release` work after `jj config set --repo`, and for a `jj` repository of its own in a workspace.
- A file that you put into a directory of `shared/` or `artifacts/` is kept in a conflict copy if another host replaces that directory with a file at the same moment.
- The files `._<name>` that macOS makes on a mount no longer count as work that is not stored, and `cp -R` into a Space no longer fails with `unable to copy extended attributes`. `kleya space artifact list` leaves them out.
- **An AWS login that has expired is named**, with the command that helps, in place of `dispatch failure`. `kleya-spaced` goes on by itself after the login. See [Troubleshooting](docs/troubleshooting.md#nothing-complete-from-its-bucket-since-).
- A mount or an attach right after an unmount works. It waits for the unmount for up to 30 seconds.
- Ctrl-C ends every wait of `kleya space` and of `kleya cap` at once.
- `kleya node harness --space` keeps the access that a Node has, right after an attach too.
- `kleya space mount` says at once if a Linux machine [can never mount a Space](docs/troubleshooting.md#this-machine-cannot-mount-a-space).
- `last_applied` in `kleya space status` no longer hides a failure on a host that is limited to workspaces.
- Reading a small file over a slow connection no longer takes seconds while other files are fetched ahead.
- Git no longer shows a `.venv` that is a link.

### Fixed: Nodes

- A new Node on Amazon Linux 2023 becomes ready after its first boot. Before, it could say for ever that it was not.
- A Node that refuses a command says so at once, with its reason. Before, `kleya` waited 30 seconds. A copy that fails half way says why, too.
- If the connection to a Node ends while a program runs, the message says that in place of `early eof`.
- A terminated Node gives up its name at once, although AWS lists it for about an hour.
- `--region` and `--profile` count for every command, also for one that has to pair a Node first.
- Commands that `kleya` proposes repeat the `--config`, `--profile` and `--region` that you gave.
- Requests to one Node no longer wait for another Node that does not answer.
- If the versions of `kleya` and a Node differ, the error names both.
- A launch that cannot read programs at `s3://` addresses says that the role of the Node may lack the right.

### Known limits

- **Update all hosts of a Space together.** An earlier version on one host can still lose files with `jj`, and stores the attribute files of macOS.
- **A bookmark or tag that was pushed with `jj` may not follow a workspace to another host.** Its files stay.
- **Kiro CLI has not been checked with a login.** Checked is only what Kleya writes for it. See [What is not checked yet](docs/library.md#what-is-not-checked-yet).
- **A Library cannot give a credential to an MCP server yet.** The server is installed and starts without it. See [Credentials](docs/library.md#credentials).
- **You cannot change which folders of a workspace stay on the host.** A file `.spaceignore` has no effect. See [the list](docs/spaces.md#spaceignore-and-local-scratch).

## v0.1.0-rc.8

**`kleya update` now updates every Kleya binary you have installed.** It looked for `kleyad`, `kleya-noded` and `kleya-spaced` under archive names that releases do not use, left them unchanged and reported success. It now finds them, compares each by its own version, and replaces them even if `kleya` itself is current. All new binaries are verified and tried before the first is replaced, `kleya` last. A release that lacks an installed binary is refused with exit status 74, and nothing is replaced. **A `kleya` from an earlier release cannot find these archives, so run `kleya update` a second time after updating from it.**

`kleya update` takes the binaries from `capabilities.bin_dir`, wherever `kleya` itself is. `--check` prints one line for each binary. `--json` also works without `--check`, prints one plan and sends all messages to stderr, and `blake3` is null for a binary that is unchanged.

`kleya cap enable`, `kleya cap update`, `kleya node provider enable` and `kleya node provider update` replace a binary of another version, and say whether they installed it, replaced it or found it current. They used to report `updated` without having replaced anything. They also install into an ordinary `0755` directory. Asking them for a binary Kleya does not publish exits with status 2. `kleya cap update --node` exits with status 2 and sends nothing if there is no local binary the Node can run, and `kleya cap enable --node` says when it pushed none.

`kleya-noded`, `kleya-node-aws` and `kleya-enroll-aws` answer `--version`, as the other binaries did.

**Breaking change.** Spaces created by an earlier release cannot be attached. Copy your work out with the earlier release first, then [move it to a new Space](docs/troubleshooting.md#missing-field-key_id-when-attaching-a-space).

Records in a Space's bucket now count only if the object store received them while their writer's grant was live. What was written then stays readable after the grant expires. Shared records need a writer grant that is not limited to workspaces. Each host remembers the newest lease it has accepted for each workspace and refuses an older one. A host's wrong clock no longer affects stored records. S3 directory buckets are refused. [`kleya space recover`](docs/spaces.md#checking-and-repairing-stored-records) checks the records of a Space, accepts a copied bucket and replaces a refused lease.

**`kleya node update` now updates `kleyad` as well.** It brings `kleyad`, then `kleya-noded`, on a paired Node to the revision of your `kleya`, whatever revision the Node runs and without `KLEYA_ALLOW_REVISION_MISMATCH`. The new `--core-binary FILE` names a `kleyad` built for the Node, as `--binary FILE` does for `kleya-noded`. The Node accepts the binary only inside an authenticated session, checks its digest and revision, and restarts into it. `kleya` waits up to four minutes for the Node to return, and the Node [puts the previous `kleyad` back](docs/nodes.md#updating-revoking-and-terminating-nodes) if the new one fails or is not confirmed. After `kleya update`, run it for each Node before any other Node command.

**`kleya node update` and `kleya cap update nodes --node` can now restart `kleya-noded` on a launched Node.** systemd refused it, so both commands put the previous `kleya-noded` back and exited with status 74. New Nodes have a sudo rule that lets `kleyad` restart capability services and nothing else. A Node launched earlier needs no change unless you removed the passwordless sudo of `ec2-user`. [Launch it again or add the rule](docs/nodes.md#letting-kleyad-restart-services) in that case, and on Linux hosts you set up yourself. If a pushed capability cannot be started, `kleyad` puts the previous binary back, starts it again, and says whether the service runs. `kleya cap enable --node` leaves a service alone that is enabled and runs, and it and `kleya cap disable --node` name the command to run on the Node if `kleyad` may not make the change. `kleya cap enable spaces --node` and `kleya cap update spaces --node` no longer exit with status 74 after they have replaced `kleya-spaced`.

Resizing the terminal no longer breaks a `kleya connect` or `kleya node harness --pty` session. If the size changed just as a message from the Node arrived, or as the program ended, the session could fail or hang.

**Breaking change.** The `kleya/core/1` handshake now also covers the QUIC connection it runs on. A Node built before this change cannot complete it and cannot be updated remotely. Relaunch such a Node, or replace `kleyad` on the host.

**`kleya node revoke` now takes effect on your host first.** It stores the revocation, closes every session with the Node and refuses the Node from then on, and only then tells the Node. It therefore works when the Node is offline or does not answer, and exits with the new status `76` in that case. Repeat the command to tell the Node again. `--json` prints the result. Every other command that needs a paired Node refuses a revoked handle with status 2. See [Revoking a Node](docs/nodes.md#revoking-a-node).

A Space no longer hangs while it is unmounted if your `PATH` has a directory in that Space, for example of an activated virtual environment.

**`cp -R <directory>/. repo/.jj/repo/` works on macOS 15**, and so does `cp -Rp` on every system. Both set the mode or times of the directory that they copy into, and a Space refused that for `repo/`, `repo/.git/`, `repo/.jj/repo/`, `ws/` and its root with `Read-only file system`. New repositories of a Space also have Git and `jj` ignore `._*`, the files in which macOS keeps extended attributes.

**What programs write just before a grant ends is no longer lost if saving it takes long.** At the end of a grant, the kernel had 10 seconds to hand over what programs had written, and the rest was gone without a word. It now begins two minutes before the end and has 45 seconds after it. The keys for the bucket and for sessions still go at the end of the grant, and files of the Space can no longer be read from then on. If something could not be saved, `kleya space status`, `mount` and `unmount` say so. [When the grant expires](docs/spaces.md#when-the-grant-expires) has the details.

**A program can no longer hang for good on a Space that was unmounted by force.** On Linux, a program with unsaved data on such a mount could not be killed, and every `sync` on the host hung with it. This happened after `kleya space unmount --force`, at the end of a grant and after a crash of `kleya-spaced`. The program now gets an I/O error at once. That needs Linux 6.5 and the right to run `tee` with `sudo`; otherwise Kleya has the kernel give up the data and [tells you](docs/troubleshooting.md#programs-or-sync-hang-after-a-space-was-unmounted-by-force) if a program still waits. `kleya space status --json` has it as `stuck_mount`. On macOS, `kleya space mount` now waits long enough to remove the mount that a crashed `kleya-spaced` has left. A mount whose server still runs is not removed by force.

A mount of a Space that lost its server can no longer make a later one report a failed write on Linux. If the new mount got the same port, `kleya space ws release` could fail once although nothing was lost.

A Node that your host controls can no longer open sessions with a `kleya-noded` on your host. Only the controller of a host can.

**Unmount and remount your Spaces after updating `kleyad`.** `kleyad` now gives a peer that has not authenticated only 64 KiB of buffer, one stream and a short time to do so, and closes the connection otherwise. It ignores a source for up to a minute after 1,024 failed dials. A `kleya-spaced` from an earlier release does not report its peers as authenticated, so a Space mounted before the update keeps working for you but serves no peers, which read from S3 instead, until you [mount it again](docs/spaces.md#garbage-collection-unmounting-and-daemon-lifecycle).

`kleyad` on newly launched Nodes is limited to half of the instance's memory and [restarts if it exceeds it](docs/troubleshooting.md#kleyad-on-a-node-restarted-with-oom-kill). A daemon that cannot accept a local client, for example because it is out of file descriptors, now tries again and keeps its sessions. It used to stop. When `kleyad` restarts by itself on a newly launched Node, the control sockets of the other daemons now stay in place. `kleyad` closes the connection of a local client that has read nothing for 30 seconds while data waits for it. It also exits, so that its supervisor restarts it, if its network endpoint closes unexpectedly.

When `kleyad` cannot connect to a peer, the error now names the reason.

When `kleyad` does not start, `kleya` now reports its exit status and how to see the reason. `kleyad` does not start if it cannot read one of its trust records, and names the file.

[`kleya space gc`](docs/spaces.md#garbage-collection-unmounting-and-daemon-lifecycle) keeps every object for at least 24 hours and is safe to run while workspaces are in use. A flush now checks that everything it uploaded is stored before it counts as done. `gc` and `unmount` exit with status 74 when they cannot confirm that data is safe, and unmount then keeps the Space's edits and leases. `kleya space recover` also finds workspaces whose stored data is incomplete, and `--ws` [restores a complete snapshot](docs/spaces.md#repairing-one-workspace). It lists the files that are lost, and `--accept-loss` keeps the damaged snapshot without them.

**Only the user who mounts a Space can use the mount.** Other local users and root are refused, so `sudo` commands and root services inside a mount fail with `Permission denied`. Setuid and setgid bits are dropped, and a file can be at most 16 GiB. On macOS the mount now uses a Unix socket. Unmount Spaces before you update, and mount them again afterwards.

**A change of a remote file in a Space now either happens completely or leaves the file alone.** Creating a file with a given size over one that existed filled it with zeros if its content could not be fetched, and now fails. A change that was still waiting for content went ahead after the file had been published to `artifacts/`, and is now refused with `Read-only file system`. Bytes of a write that had failed, for example because the disk was full, could show up in a file that grew later. Such a gap now always reads as zeros.

**One slow file no longer holds up a whole Space.** A Space now answers requests at the same time, so a program that waits for a file from S3 or a peer does not delay others that use files which are already there.

**A full disk no longer breaks a Space.** The chunk cache now leaves 5 % of its disk free, or 10 GiB if that is less, and makes room for your files. If the disk is full nevertheless, writes fail with [`No space left on device`](docs/troubleshooting.md#no-space-left-on-device-inside-a-space) instead of an I/O error, remote files stay readable although they cannot be cached, and files can still be removed. Renaming a file over another one no longer loses the other one if the disk is full. `df` shows the real size and free space of the disk. A full cache no longer slows down every read.

`kleya space unmount` now unmounts before it flushes, so that everything your programs wrote is stored. A busy mountpoint exits with status 74 and changes nothing. If the flush fails, the Space is no longer mounted but keeps its edits. When a grant expires, the Space is unmounted and its keys are removed from memory; [mount it again](docs/spaces.md#when-the-grant-expires) to go on with your edits. Attaching a workspace that the host already holds no longer replaces its files with the stored version. If a killed `kleya-spaced` has left its mount behind, `kleya space mount` removes it. `rm -rf` of a large directory in a mount no longer fails with `Directory not empty`. On newly launched Nodes, systemd gives a stopped `kleya-spaced` 90 seconds instead of 15 to store its edits.

**Edits in a Space now survive a restart.** Edits that are not in the bucket yet stay in an [encrypted local store](docs/spaces.md#what-stays-on-a-host) when `kleya-spaced` is stopped or killed, when the host restarts, and after `kleya space unmount --force` or `--offline`, all of which used to delete them. Mount the Space again to go on. If another host has taken a workspace meanwhile, your edits go to quarantine. They are stored in the bucket before the other host's version appears, so a crash in between loses nothing. The host keeps the quarantine after an unmount too, which used to delete it.

- **Breaking change.** `kleya space unmount --force` and `--offline` keep unstored edits, and say so. To delete them, use the new `--discard`, which names what would be lost and asks.
- `kleya space status` shows for each workspace whether its edits are stored, and also works when nothing runs. `--json` adds `daemon_running`, `store_retained`, `store_flushed` and `durability`.
- A file that you move out of a workspace, or into an ignored directory in it, now keeps its content for as long as the host does. If you had not changed the file, it could become unreadable once garbage collection had removed its content from the bucket.
- What is only on this host in `repo/`, `artifacts/` or `shared/` now stays there after an unmount, and `status`, `unmount`, `ws release` and `kleya terminate` name it.
- `kleya terminate` asks if a Space on the Node may have unstored edits after a crash or restart of its daemon. It used to find nothing to lose.
- **Launch Nodes with Spaces again.** On a launched Node, nothing started `kleya-spaced`, and it could not reach `kleyad`. `kleya space attach --node` now starts it, and `kleyad` starts it after a restart of the Node if a local store is there.
- **Breaking change.** Unmount all Spaces with the earlier release before you update. This release does not read the local files of an earlier one, and you can delete the `run-*` directories that it left below `~/.config/kleya/spaces/<name>/`.

**Writing a large file into a Space on Linux no longer stalls.** From 8 MiB on, some of the writes that Linux sends at the same time were put off for 5 seconds, again and again, so a file of 100 MiB took a minute.

**What a program syncs in a Space now survives a power failure.** Kleya answered every write as if it were on the disk, although a power failure could still take it and leave files unreadable. It now syncs the local store before it answers `fsync`, and before it answers that a file was created, renamed or removed. Writes that a program does not sync need not wait for the disk. After a power failure, or if `kleya-spaced` is killed, only what was not synced can be missing. Many small files take longer to write if the disk is slow to sync. If the disk reports an error, writes fail until you [mount the Space again](docs/troubleshooting.md#every-write-to-a-space-fails-with-inputoutput-error).

**A host now notices within about 20 seconds that another one has taken its workspace.** It used to notice only at the next flush, so an idle host could go on writing for hours into a workspace that it no longer held. `kleya-spaced` now [checks each lease](docs/spaces.md#lease-heartbeats-and-offline-modes) every 20 seconds, makes a workspace that was taken read-only and moves its edits to quarantine.

- **`--lease-mode strict` now has an effect.** After 120 seconds without S3, also if the host slept meanwhile, the workspace is read-only and `kleya space status` shows it as `paused`. Its edits stay on the host, and it is writable again by itself once S3 answers and nobody has taken it.
- **Breaking change.** `kleya space mount` now defaults to `--lease-mode optimistic`, so that you can go on writing offline. Nodes stay `strict`. `kleya space ws attach` without `--lease-mode` takes the mode with which the Space was last mounted or attached on the host.
- **Breaking change.** [`kleya space exec`](docs/spaces.md#programs-in-a-workspace-that-was-lost) ends its program and exits with status 75 when the workspace is paused or was taken by another host, and does not start it if that is so already.
- A command for a workspace that another host has taken exits with status 75. It used to report that the workspace was not found.

**You can now get edits back from a quarantine with one command.** Until now you had to compare and copy files by hand, and could delete a quarantine only together with everything else that the host had not stored. The new [`kleya space quarantine`](docs/spaces.md#getting-edits-back-from-a-quarantine) works on one at a time.

- `list` shows the quarantines of all hosts, also of one that is gone, what is in them, and whether all of it can be read.
- `restore` brings the edited files back to a workspace that you hold. If somebody has changed a file since, that version stays, and yours is put beside it as `<file>.conflict-<host>`. The commits and branches of the quarantine appear below `space/<ws>@epoch-<N>/`. `--dry-run` shows what would happen.
- `delete` deletes one quarantine on this host and in the bucket, and asks first. With `--yes`, it refuses to delete commits or artifacts that this host has nowhere else, unless you add `--discard-commits`. After the last one, `kleya space unmount` deletes the local store as usual.
- `kleya space gc` now keeps the list of files that the edits in a quarantine started from.

**Edits in a Space are now stored in the bucket while you work.** They were uploaded only when you released a workspace or unmounted the Space, so losing the host lost all of them. Now each workspace is [stored in the background](docs/spaces.md#when-edits-are-stored), usually within half a minute, and later in a large workspace or on a slow connection. Programs do not wait for it.

- `kleya space ws flush <name> <ws>` waits until every edit made so far is stored.
- `kleya space status` and its `--json` have the new state `flushing`.
- Only files that changed since the last flush are read and uploaded. Every flush used to upload all files again that had been changed since the workspace was attached. A large file is no longer read into memory as a whole.
- If an upload fails, it is repeated by itself and goes on where it stopped.
- Ten minutes after its last change is stored, a file no longer takes space on the host outside the [chunk cache](docs/spaces.md#chunk-cache-and-disk-space). A full disk ends that wait.
- Files of 1,025 to 4,096 bytes are now stored as chunks of their own and no longer in the list of files, which every flush uploads. The first read of such a file on another host fetches it.

**Hosts now share branches, artifacts and `shared/`.** Commit to `main` on your laptop, and `main` moves on every other host that has the Space mounted, without a push or fetch. Tags, `jj` operations, files in `artifacts/` and everything in `shared/` are [shared in the same way](docs/spaces.md#branches-that-all-hosts-share) by every host with access to the whole Space. All of this used to stay on its host.

- If two hosts change a branch differently, the second value is kept as `space-diverged/<branch>-<host>` until you merge it. A branch that you have checked out does not move under your files. Files that differ are kept as `<name>.conflict-<host>`.
- **Breaking change.** Creating a file exclusively, `mkdir`, links, renames and removals in `shared/` are [decided by the bucket](docs/spaces.md#files-in-shared) and succeed on exactly one host. They take a request to the bucket, and still fail while offline.
- **Breaking change.** A host that is limited to workspaces with `--ws` can read `shared/` but no longer change it, except for claims. Its commits and artifacts reach others with its workspace.
- Connected hosts hear at once of a shared branch, `jj` operation or file that was stored. Others look every 30 seconds.
- `kleya space unmount` and `kleya terminate` also wait for shared data to be stored.
- `kleya space recover --shared` [repairs the shared data](docs/spaces.md#repairing-shared-data) if the bucket has lost it and no host has it any more. The plain check looks at it too.

**Agents on several hosts can now claim tasks.** Creating a file exclusively in `shared/claims/`, for example with `set -o noclobber` in a shell or mode `x` in Python, [succeeds on exactly one host](docs/spaces.md#claiming-tasks-in-sharedclaims), because the bucket decides it. Removing the file releases the task. It also becomes free when the grant of the host ends or is revoked, so an agent that is gone blocks nothing for good. Exclusive creation used to be decided by each host alone, so two could succeed. Files that a host already has in `shared/claims/` move to `shared/claims.local/`.

- While a host is offline, `shared/` now also refuses `mkdir`, links and removal, as it did exclusive creation and renames.
- `kleya space gc` deletes claims that ended, once their record is 30 days old. **Breaking change.** Its output has the new field `expired_claims`.
- Update `kleya` and `kleya-spaced` together on every host.

**A workspace now appears in the mount only when it is complete.** `kleya space ws attach` and `kleya space mount --ws` made it visible and writable before its files were loaded. A file written in that time could be deleted without a message, and one written after an attach that had failed was never stored. A program that looked for a file too early, such as an editor or an indexer, could make the kernel report that file as missing for seconds, or until something else changed in its directory, although it was stored. Files of a newly attached workspace are now found as soon as the attach succeeds. Unmount and mount your Spaces again after updating.

**Commits in a Space now reach your other hosts.** They existed only on the host where you made them until you pushed them. Now each host stores its commits, branches, `jj` bookmarks and artifacts with the workspaces it holds, and [every other host shows them](docs/spaces.md#commits-of-other-hosts), usually within a minute.

- `space/<ws>/<branch>` is a branch of the host that holds `<ws>`, and `space/<ws>/head` the commit that the workspace is at. Read and merge them like any remote branch. No host moves a branch of another. Artifacts of other hosts are in `artifacts/.ws/<ws>/`. A file in `artifacts/` is shared once it is renamed into place. One that was written directly to its path stays on its host, and `kleya space status` names it.
- The size of a workspace makes no difference to other hosts. They read what is new in its commits, branches and artifacts, and not the list of its files, which takes many megabytes in a large checkout. If part of that data is missing or damaged in the bucket, they go on to show the branches and artifacts that they had, and `kleya space status` says why.
- A workspace that another host attaches goes on with its branch, what was staged, an unfinished rebase and its `jj` operations. It used to come without them.
- `kleya space ws release` and `kleya space unmount` store the commits too, and fail if they cannot. The Space then stays mounted, so that you can repair the repository. `unmount --force` keeps the commits on the host instead.
- `kleya space status` shows when commits were last stored and applied, copies of branches that differed, and what stays on the host, such as tags and stashes. `--json` adds `durability.shared`.
- `jj` 0.39.0 or newer is needed to share `jj` bookmarks and operations.
- `kleya-spaced` now keeps the Git settings that a Space needs in every existing repository, and adds the format version and the extension for worktrees with relative paths. Your other settings and your comments stay as they are. **Git older than 2.48 refuses a repository with this extension**, so update Git on every host that uses the Space.
- A connected host that reads slowly or not at all no longer holds up the storing of your edits. If it has not taken a message after 5 seconds, its connection ends, and it finds the changes in the bucket.
- `kleya-spaced` takes much less memory on Linux machines with many processors: 1.2 to 1.4 GB instead of 5 to 6 GB with 100,000 files checked out. Nodes that are already launched [need a setting for that](docs/spaces.md#memory-of-kleya-spaced).
- [One agent can merge the work of the others](docs/spaces.md#merging-the-work-of-several-agents) on a Node of its own.
- On macOS, `git worktree add` now works in a Space. It failed with `Permission denied`.
- On macOS, reading files in a workspace no longer causes flushes. Programs that map files into memory, such as `git` and `jj`, made them count as edited.

**`kleya space ws release` no longer loses edits made while it runs.** It now stores what open files still had in the kernel's cache, and makes the workspace read-only before it reads the files. If it fails, you can write again. Files that stay open across a release and a new attach report `Stale file handle`. If another host has taken the workspace, edits made while that is being found out are kept in the [quarantine directory](docs/spaces.md#epoch-fencing-exitcode75--wsquarantine) too. Programs that change a file at several places at once, right after it was attached, no longer undo each other's changes. An attach that fails gives the lease back.

**Breaking change.** `kleya terminate --yes` no longer terminates a Node whose Spaces did not confirm that their edits are stored. It names them and asks, for at most 60 seconds, and exits with status 10 if there is no terminal. Scripts that accept the loss add `--discard-unflushed`. See [`kleya terminate`](docs/cli-reference.md#kleya-terminate).

**Text from a Node, a plugin or a bucket can no longer control your terminal.** `kleya` shows control characters and bidirectional controls in names, reasons and paths [as escapes such as `\u001b` and `\n`](docs/cli-reference.md#stream----json-output-contract), in results, prompts and logs. Text in any language is unchanged, `--json` still gives the exact values, and the output of `connect`, `node exec`, `node harness`, `node apply` and `space exec` is passed through as before. The daemons and `kleya-node-aws` escape their logs too. Logs, help and usage errors no longer have color.

`kleya` now checks every message it receives and refuses an invalid one with exit status 74, without quoting it. Two exit statuses change for scripts. An invalid reply of a compute or session provider returns 74 instead of 2. Output that cannot be written, for example into a closed pipe, returns 74 instead of 101, or instead of 0 for `--help`.

`node exec`, `node harness` and `connect` no longer lose the end of the output when the program that reads it is slow, such as a pager, and no longer report success if output was lost. They end when the remote program ends, without waiting for a key press or the end of the input.

**You can now end a host's access to a Space before its grant expires.** [`kleya space revoke`](docs/spaces.md#removing-a-member) ends every grant of one host, releases its workspaces and gives the Space new keys, so that others accept nothing that the host stores afterwards, and it cannot read what is written with the new keys. It can still read what was stored before. The host need not be reachable. Remove its access to the bucket as well. `kleya space members` lists who has access, and `kleya space rotate-keys` changes the keys without ending anyone's access. Neither command leaves a host behind without saying so.

**`kleya node revoke` now also offers to end the Node's access to your Spaces.** Once the Node is revoked, it looks for it in the Spaces configured on this host, names those in which it has access, and asks on a terminal. `--spaces` does it without a question, and `--json` then lists what became of each Space. The exit status is `1` if you agreed and a Space is left; `74` and `76` keep their meaning. Without a terminal and without the flag nothing changes. See [Revoking a Node](docs/nodes.md#revoking-a-node).

Commands for a Space now refuse a configuration file `~/.config/kleya/spaces/<name>.json` that is a copy of another Space's. They used to act on the Space named inside it.

**A Space can be read again after its access record is lost everywhere.** If the bucket, your machines and all hosts have lost the record, [`kleya space recover --lost-record`](docs/spaces.md#a-lost-access-record) finds the keys that stored files need and writes a new record. Nothing shows any more whom you had revoked, so it ends the access of every host, including those that are offline, and you attach again those that should have it. `--dry-run` shows what is lost and who last wrote each workspace. If nothing shows that a host still had access when it stored something, the command changes nothing until you have decided about it: `--keep` if it had access, or `--revoked` with the time when you had revoked it, so that what it stored afterwards does not count.

`kleya space attach --node` refuses a host that names another endpoint than the one it was paired with.

`kleya space mount`, `kleya space attach` and `kleya space creds sync` now read the bucket before they issue anything, so the machine with the root key needs `kleya-spaced` and access to the bucket for them too. Hosts check once a minute whether their access has ended.

**Files in a Space that are not on this host yet are now read faster.** `kleya-spaced` fetches the chunks that one read touches side by side instead of one after the other, fetches a chunk only once however many programs wait for it, and learns in the background what the bucket holds. Reading a large file that is already here no longer gets slower with its size. Hosts that have the same Space attached now [find each other by themselves](docs/spaces.md#where-file-contents-come-from) and read from each other before they read from the bucket. They were supposed to before, but nothing connected them. Update `kleya`, `kleyad` and `kleya-spaced` together on every host, restart `kleyad`, and mount your Spaces again.

**A Space now reads each file from the source that is fastest for you.** `kleya-spaced` measures how fast other hosts and the bucket answer, instead of always asking hosts first. If a source takes unusually long, it asks a second one as well and takes the first answer. Reading a large file from start to end fetches the next chunks in advance: with one request at a time over a connection with a 50 ms round trip, 18 MiB/s instead of 1.3. A slow link no longer cuts off chunks that are still arriving. Reads over 1 Mbit/s now finish in time.

**Reading many small files that are not on this host is faster.** `kleya-spaced` fetches small files that are stored close together with one request, and goes on fetching the files of a directory for as long as you read there. It used to stop after the first 32. A host whose connection breaks is dialed again at once instead of up to a minute later. Because of that, a host that is connected to others usually also notices within seconds, rather than up to a minute later, that the keys of the Space have changed.

To decide yourself, give hosts a site with `--site` on `kleya space mount`, `kleya space attach`, `kleya launch` and `kleya node harness`, and write [rules](docs/configuration.md#hydration-rules) for reading between sites. `kleya space status` shows each source and the chunk cache, in `--json` as `hydration`. Update `kleya` and `kleya-spaced` together on every host.

**Breaking change.** A Node can now change only the workspaces of a Space that you name. `kleya space attach --node` without `--ws` used to give it the whole Space; it now exits with status 2, signs nothing and names the workspaces that the Node holds. `--ws` can be given more than once, up to 64 times. The new `--shared-write` gives access to the whole Space, without a limit to workspaces, also for `kleya launch --space` and `kleya node harness --space`. Without it, `kleya node harness --space` gives access to `--ws`, by default `main`. See [What a Node may change](docs/spaces.md#what-a-node-may-change).

`kleya node harness --space` no longer replaces a live grant that allows what you ask for, so starting an agent does not shorten the Node's access or narrow it. It says on stderr what the grant allows. When this command or `kleya space attach` does replace a grant, stderr says what the Node loses. A Node stores the edits and commits of a workspace that the new grant leaves out before the grant takes effect, and keeps those that it cannot store. They could be lost before if a program had just written them. Unmounting such a Space no longer fails if everything of that workspace is stored.

**Breaking change.** `kleya space mount --ws` no longer limits your own machine to that workspace. `kleya space members` shows `workspaces=shared-write` instead of `all` for a host that may change the whole Space, and `shared_write` with `--json`. `kleya space status` shows what the grant of the host allows and when it ends, with `--json` as `grant`.

**`kleya space artifact publish` now makes a file appear only once it is complete, and `list` shows files in directories.** The command wrote to the final path, so that others could read half a file, a failed copy destroyed the earlier version, and the file stayed writable. A directory that you rename into `artifacts/` is now published with everything in it. `list` leaves out files that were [written directly to their path](docs/spaces.md#artifacts-and-shared) and says so.

Large files in a Space are now cut into chunks of 64 KiB on average, as documented. The chunks used to average about 25 KiB, which meant more requests for the same content. What is stored stays readable. Existing content is chunked anew when it changes.

Releases now carry the [agent skill](README.md#agent-skill-optional) as `using-kleya.skill` and its installer as `install-skill.sh`. No release up to `v0.1.0-rc.6` has them, so the documented `install-skill.sh` URL was not found. The installer now takes the skill from its own release. It used to ask for the latest release that is not a prerelease, and there is none.

The shell installer now installs on Amazon Linux 2023, x86_64 and aarch64. It required glibc 2.35 and refused Amazon Linux 2023's 2.34, although the binaries need no newer than 2.34. It now requires 2.34, and a release fails if a Linux binary would need more.

**x86_64 macOS is no longer built.** Releases cover Linux on x86_64 and aarch64 and macOS on Apple silicon. A `kleya` built from source on an Intel Mac cannot `kleya update` and says that no release is published for its target.

`kleya remote copy HANDLE SOURCE DEST` [copies one file](docs/nodes.md#resumable-blake3-file-copy-kleya-node-copy) from or to a box, with the box path written after a colon. Copies are streamed without a size limit, checked by BLAKE3 and written atomically. `--force` replaces an existing destination and `--resume` continues an interrupted copy from the box. A file's stream is compressed like a program's, with the same `KLEYA_NO_COMPRESSION=1`. Between London and Virginia 1 GiB arrives in 3 to 4 seconds, as fast as `remote exec cat`.

`kleya update`, also `kleya upgrade`, [replaces the `kleya` you run with the newest release](docs/getting-started.md#6-update-kleya). It shows the installed and the available version and asks first. `--yes` skips the question, `--check` only reports, `--version` installs a named release and `--pre` considers prereleases. Without a terminal and without `--yes` it refuses. The download is verified against a BLAKE3 digest that releases now publish as `blake3.sum`, and a release without one is refused, which includes every release up to `v0.1.0-rc.4`.

`kleya remote update BOX` pushes the service of your `kleya`'s revision to a paired box, so a box no longer has to be relaunched after the CLI is updated or rebuilt. It works whatever revision the box runs. The box checks the executable's BLAKE3 digest and revision before it swaps it in, keeps the previous one, and puts it back if the new service does not start or is not seen working by the controller within two minutes. Use `--binary FILE` to push a Linux executable you built, which a `kleya` that is not a release needs. Boxes launched before this release cannot take an update and must be relaunched. **The service now runs from `/opt/kleya/bin/kleya`**, owned by `ec2-user`, with `/usr/local/bin/kleya` a link to it.

Output from `remote exec` and `remote harness`, and input piped to them, is no longer held to about 16 MiB/s on a long path. Between London and Virginia 1 GiB of output took 2.6 seconds, down from 66. Without `--pty` these commands now [compress their streams with zstd](docs/nodes.md#interactive-exec-harness-and-connect), which carries text about three times faster on links slower than about 2 Gbit/s and over a relay. Compression is on by default. Set `KLEYA_NO_COMPRESSION=1` on a faster link, where it costs more time than it saves. A command on a kept connection saves one network round trip. Each end may hold up to 64 MiB per stream, and 136 MiB per connection, for a reader that has stopped reading.

The CLI and the Linux service must now be built from the same revision, and each announces the commit it was built from. A command to a box whose service is from another revision ends at once and [names both revisions](docs/troubleshooting.md#revision-mismatch-between-kleya-and-kleya-noded-exit-74). `KLEYA_ALLOW_REVISION_MISMATCH=1` connects anyway, with a warning, so that a box can be given a new service. After updating or rebuilding the CLI, the first command reports the revision of the daemon the earlier build left running and asks for `kleya daemon stop`.

Kleya now starts a [local daemon](docs/architecture.md#core-kleyad) on demand to reuse authenticated iroh connections between commands. Update both ends for reuse. A home directory too long for a Unix socket path falls back to a direct connection with a warning.

**Breaking change.** Launch now defaults to an outbound iroh service with SSH disabled. Set up a [pinned Linux artifact and enrollment](docs/nodes.md) before launching. Automatic enrollment requires a dedicated KMS key and restricted instance profile. Manual enrollment requires independent fingerprint verification. Use `launch --ssh` for templates, SSH grants, forwarding or tmux. Existing service jobs never replay on reconnect.

**AWS profile migration warning** — Previously ignored Kleya profile settings now apply to EC2 and SSM. A non-default file value can change your target account without a new flag. Check your config and identity before upgrading. Environment credentials can still determine the effective identity. Profile selection does not verify the account.
