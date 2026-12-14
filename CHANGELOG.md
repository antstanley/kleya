# Unreleased

**AWS profile migration warning** — Previously ignored Kleya profile settings now apply to EC2 and SSM. A non-default file value can change your target account without a new flag. Check your config and identity before upgrading. Environment credentials can still determine the effective identity. Profile selection does not verify the account.
