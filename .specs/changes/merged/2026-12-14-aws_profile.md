# Change — Honor explicit AWS profile selection for EC2 and SSM

**Status:** Merged · **Merged:** 2026-12-14 · **Date:** 2026-12-14 · **Owner:** Ant Stanley · **Target:** Repo-wide

Apply an explicit Kleya profile consistently to both SDK loaders. A non-default file profile becomes an override when higher-priority inputs are absent. Preserve SDK discovery when no Kleya override is active and AWS_PROFILE is unset.

## Motivation

Clap accepts a profile and the config records a default, yet neither loader uses them. An operator can believe a command targets a different AWS profile. Passing the built-in string default unconditionally would also change existing SDK-selected sessions.

## Affected spec pages

| Canonical page | Change |
|---|---|
| [02-cli-surface.md](../../02-cli-surface.md) | Define override order |
| [03-configuration.md](../../03-configuration.md) | Define file fallback and update the default_profile row |
| [06-launch-and-connect.md](../../06-launch-and-connect.md) | Update profile row |
| [11-credentials-and-sso.md](../../11-credentials-and-sso.md) | Apply the same selection to both clients |

## Proposed changes

### `.specs/02-cli-surface.md` → Global flags (Modify)

> `--profile <name>` overrides `KLEYA_PROFILE`. A blank selected name returns ConfigInvalid before any AWS call. The profile selects SDK configuration and does not verify account identity.

### `.specs/03-configuration.md` → Precedence (Modify)

Replace the profile-selection sentence only. Keep region and file selection unchanged.

> The AWS profile order is `--profile`, `KLEYA_PROFILE`, nonblank `AWS_PROFILE`, then a non-default file profile. With no selection, the SDK resolves its own defaults. The file value `default` leaves SDK behavior intact. A blank selected file value is invalid. If AWS_PROFILE is present but empty or whitespace-only, skip it when considering the file. If that leaves no selection, explicitly pass the named default profile to both SDK loaders. An unset AWS_PROFILE with no selection leaves the SDK override unset.

### `.specs/03-configuration.md` → Built-in defaults (Modify)

> `default_profile` defaults to `"default"`. This file value delegates to the SDK. An explicit `--profile default` selects the named default profile.

### `.specs/06-launch-and-connect.md` → Zero-config defaults (Modify)

> AWS profile selection follows the configuration precedence rules for AMI lookup and EC2 operations alike.

### `.specs/11-credentials-and-sso.md` → Profile and region resolution (Modify)

Replace the profile rows and profile explanation only. Keep the region and provider rows.

> Dispatch resolves the profile once. An explicit flag or Kleya environment binding supplies the SDK profile name. Otherwise a nonblank AWS_PROFILE delegates selection to the SDK. Without it, a file profile other than `default` supplies the name.
> With no Kleya or file override, blank AWS_PROFILE selects the literal default profile explicitly, while an absent variable leaves SDK discovery unchanged. The process environment remains untouched.
> Both clients use the same region and profile decision. The process environment is unchanged. SDK credential precedence still applies. An SDK failure propagates without a Kleya retry under another profile.

## Implementation notes

1. Add a pure selector near `crates/kleya-cli/src/dispatch.rs:23` taking the clap selection, AWS_PROFILE and file value. Treat whitespace-only Kleya inputs as invalid when selected. Keep unset and blank AWS_PROFILE distinct. An empty SDK variable can reach the profile loader unchanged. When the file supplies no effective override, explicitly select default for blank and use no override for unset. Preserve the raw config for display.
2. Thread the optional override into `crates/kleya-aws/src/client.rs:5` and the SSM construction at `crates/kleya-cli/src/dispatch.rs:43`. Apply the same profile configuration before loading either client. Keep endpoint injection available for emulator tests. Preserve the existing client helper for callers without an override.
3. Test isolated combinations of unset, empty, whitespace and named AWS_PROFILE with absent, default and named file values. Assert the effective SDK selection on both loaders. Include explicit default and rejected blank Kleya overrides. Use temporary SDK profiles and offline fixtures to verify EC2 and SSM agree, without printing credentials or contacting AWS. Check that a failed selected profile causes no application fallback.
4. Update CLI help and README examples. Publish a migration warning in release notes and README before enabling previously ignored profile inputs. Explain that a non-default file value can change the target account without a new flag. Explain that environment credentials can still determine the effective identity.

## Merge plan

1. After the checks above pass and the change ships, apply each block to its named section and update the page dates.
2. Remove the corresponding resolved questions and reconcile the user guide. The canonical schema stays unchanged.
3. Mark this proposal Merged, add the merge date and move it to `changes/merged/`. Adjust relative links for the extra directory.
4. Replace its pending entry in [the index](../../README.md#change-specs) with a history link and verify all links.

## Assumptions and open questions

**Assumptions**

- The built-in file default and an explicitly written file value of default are indistinguishable after parsing.

**Decisions**

- *Compatibility.* **Kept AWS_PROFILE ahead of a file fallback.** A preselected AWS environment remains authoritative unless the operator provides a Kleya override.

**Open questions**

- (None at this stage.)
