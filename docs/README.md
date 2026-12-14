# Kleya documentation

The [canonical specification index](../.specs/README.md) covers the CLI, core, AWS adapter and bootstrap assets.
See the [user guide](../README.md), [contributor guide](../CONTRIBUTING.md) and [live AWS checks](e2e-aws.md).

## Historical drafts

The design docs that preceded this canonical spec set, and the in-flight drafts that propose new work, live under [`superpowers/specs/`](superpowers/specs/):

- [2026-05-16-kleya-bootstrap-design.md](superpowers/specs/2026-05-16-kleya-bootstrap-design.md) — the original monolithic design doc.
- [2026-05-18-review-fixes-design.md](superpowers/specs/2026-05-18-review-fixes-design.md) — the review-fix delta applied before v0.1.0-rc.2.
- [2026-05-19-spec-gaps-design.md](superpowers/specs/2026-05-19-spec-gaps-design.md) — three gaps between v0.1.0-rc.2 and the bootstrap/review-fix specs (`--regenerate-key`, Floci instance lifecycle, user-data size integration test). Implemented post-`v0.1.0-rc.2`.
- [2026-05-19-sso-login-design.md](superpowers/specs/2026-05-19-sso-login-design.md) — **Withdrawn.** Proposed adding a `kleya sso login | logout | status` subcommand tree backed by `aws-config`'s `credentials-login` feature. Withdrawn after operator decision that AWS authentication must happen outside kleya. The canonical record of the consumption-only behaviour kleya actually ships is at [specs/11-credentials-and-sso.md](../.specs/11-credentials-and-sso.md).

Drafts marked `Status: Draft` describe proposed changes, not shipped behaviour. They are promoted into the canonical spec set when the work lands.
