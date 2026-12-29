# Infrastructure & Docs Publishing Bootstrap Runbook

This document covers one-time AWS account bootstrap and ongoing operations for Kleya's public web properties:

| AWS Profile | Domain | Stack | Analytics | GitHub OIDC Role |
|---|---|---|---|---|
| `kleya-sandbox` | `staging.kleya.dev` | Docs (`blogwright`, `config/staging.jsonc`) | `blogwright-analytics` (`staging-kleya-analytics`) | `staging-kleya-gh` |
| `kleya-sandbox` | `kleya.dev` | Docs (`blogwright`, `config/production.jsonc`) | `blogwright-analytics` (`production-kleya-analytics`) | `production-kleya-gh` |
| `kleya-sandbox` | `dl.kleya.dev` | Release downloads & installers ([`infra/downloads/`](downloads/README.md)) | — | `kleya-downloads-upload` (`downloads` GitHub env) |

Everything runs in one AWS account, `827035358615`, through the profile `kleya-sandbox`. The docs resources of each environment have names that start with `staging-` or `production-`, and the downloads stack uses `kleya-downloads`, so they do not collide.

---

## 1. Prerequisites

1. **AWS account & Route 53 hosted zone (provisioned out of band):**
   - Account `827035358615` owns the `kleya.dev` Route 53 hosted zone (`Z084875113PBUSM4EK8OK`). The records of `staging.kleya.dev` and `dl.kleya.dev` are in it too.
   - Because `manageDns: true` is set in both `config/staging.jsonc` and `config/production.jsonc`, `blogwright bootstrap` automatically creates ACM certificate validation CNAMEs and Route 53 A/AAAA alias records in that hosted zone.
2. **Local AWS CLI profile:** Configure a named profile `kleya-sandbox` for that account (and sign in with `aws sso login --profile kleya-sandbox`) with permissions to bootstrap S3, CloudFront, ACM, Route 53, IAM, Lambda MicroVMs, CloudWatch Logs, Firehose, Glue, Secrets Manager, and S3 Tables in `us-east-1`.
3. **Local toolchain:** Node.js 24 and `pnpm` 12.29.0:
   ```bash
   pnpm install --frozen-lockfile
   pnpm run blogwright:check
   ```

---

## 2. Bootstrap Staging (`kleya-sandbox` -> `staging.kleya.dev`)

### 2.1 Verify identity and pin `aws.accountId`

```bash
aws sso login --profile kleya-sandbox
pnpm exec blogwright whoami staging
```

Check that `whoami` prints the account ID pinned as `"accountId"` in the `"aws"` block of [`config/staging.jsonc`](../config/staging.jsonc). Every command refuses to run against another account:

```jsonc
  "aws": {
    "profile": "kleya-sandbox",
    "accountId": "827035358615"
  },
```

### 2.2 Bootstrap site infrastructure and analytics

```bash
# Reconcile S3 bucket, CloudFront distribution, ACM cert, Route 53 records,
# Lambda MicroVM builder, and `staging-kleya-gh` GitHub OIDC deploy role:
pnpm exec blogwright bootstrap staging

# Reconcile Firehose stream, S3 Tables Iceberg bucket (`staging-kleya-analytics`),
# Glue metadata, and salted visitor-hash secret (`kleya/staging/analytics-salt`):
pnpm exec blogwright analytics bootstrap staging
```

### 2.3 Run initial deploy and verify analytics

```bash
pnpm exec blogwright deploy staging
pnpm exec blogwright status staging
pnpm exec blogwright analytics status staging

# Open the local analytics dashboard (http://127.0.0.1:4317):
pnpm exec blogwright analytics dashboard staging
```

---

## 3. Bootstrap Production (`kleya-sandbox` -> `kleya.dev`)

### 3.1 Verify identity and pin `aws.accountId`

```bash
aws sso login --profile kleya-sandbox
pnpm exec blogwright whoami production
```

Check that `whoami` prints the account ID pinned in the `"aws"` block of [`config/production.jsonc`](../config/production.jsonc):

```jsonc
  "aws": {
    "profile": "kleya-sandbox",
    "accountId": "827035358615"
  },
```

### 3.2 Bootstrap site infrastructure and analytics

```bash
# Reconcile S3 bucket, CloudFront distribution, ACM cert, Route 53 records,
# Lambda MicroVM builder, and `production-kleya-gh` GitHub OIDC deploy role:
pnpm exec blogwright bootstrap production

# Reconcile Firehose stream, S3 Tables Iceberg bucket (`production-kleya-analytics`),
# Glue metadata, and salted visitor-hash secret (`kleya/production/analytics-salt`):
pnpm exec blogwright analytics bootstrap production
```

### 3.3 Run initial deploy and verify analytics

```bash
pnpm exec blogwright deploy production
pnpm exec blogwright status production
pnpm exec blogwright analytics status production

# Open the local analytics dashboard (http://127.0.0.1:4317):
pnpm exec blogwright analytics dashboard production
```

If production already accumulated CloudFront access logs before analytics was enabled, backfill historical days once:

```bash
pnpm exec blogwright analytics backfill production
```

---

## 4. Configure GitHub Actions Variables & Environments

`blogwright` binds each GitHub OIDC deploy role to a strict `sub` claim — **do not mismatch the workflow environment configuration**:

| GitHub Scope | Variable Name | Value | Required OIDC `sub` Claim | Workflow |
|---|---|---|---|---|
| **Repository variable** *(no GitHub environment)* | `AWS_STAGING_DOCS_ROLE_ARN` | `arn:aws:iam::827035358615:role/staging-kleya-gh` | `repo:antstanley/kleya:ref:refs/heads/main` | [`.github/workflows/docs-staging.yml`](../.github/workflows/docs-staging.yml) |
| **`production` environment variable** *(or repository variable)* | `AWS_PROD_DOCS_ROLE_ARN` | `arn:aws:iam::827035358615:role/production-kleya-gh` | `repo:antstanley/kleya:environment:production` | [`.github/workflows/docs-release.yml`](../.github/workflows/docs-release.yml) |
| **`downloads` environment variable** | `AWS_DOWNLOADS_ROLE_ARN` | `arn:aws:iam::827035358615:role/kleya-downloads-upload` | `repo:antstanley/kleya:environment:downloads` + `release.yml@refs/tags/v*.*.*` | [`.github/workflows/release.yml`](../.github/workflows/release.yml) ([CDK setup](downloads/README.md)) |
| **`downloads` environment variable** | `AWS_DOWNLOADS_BUCKET` | `kleya-downloads-827035358615` | — | [`.github/workflows/release.yml`](../.github/workflows/release.yml) ([CDK setup](downloads/README.md)) |

> **Critical OIDC rule:** `.github/workflows/docs-staging.yml` intentionally omits a GitHub `environment:` block so GitHub mints `sub = repo:antstanley/kleya:ref:refs/heads/main`, matching `staging-kleya-gh`. Adding `environment: staging` would change `sub` to `repo:antstanley/kleya:environment:staging` and break `AssumeRoleWithWebIdentity`. Conversely, `.github/workflows/docs-release.yml` sets `environment: { name: production, url: https://kleya.dev }` so GitHub mints `sub = repo:antstanley/kleya:environment:production`, matching `production-kleya-gh`.

Create the `production` and `downloads` GitHub environments under **Settings → Environments** (optionally enabling required reviewers or tag-branch protection rules on `production`).

---

## 5. Triggering Docs Releases & Day-2 Operations

- **Staging (`staging.kleya.dev`):** Deploys automatically on every push to `main` touching `docs/`, `apps/website/`, `config/staging.jsonc`, or `.github/workflows/docs-staging.yml` (or manually via `workflow_dispatch`).
- **Production (`kleya.dev`):** Deploys via `.github/workflows/docs-release.yml` on:
  - Any published GitHub Release (`release: [published]`)
  - Any pushed docs release tag (`docs-v*`, e.g. `docs-v2026.12.1`)
  - Manual **Run workflow** (`workflow_dispatch`, with optional `refresh: true` to re-upload unchanged files with fresh metadata)
  - Reusable `workflow_call` from other release workflows
- **Local inspection & recovery:**
  ```bash
  # Check live infrastructure drift
  pnpm exec blogwright status production

  # List deployment hashes and inspect MicroVM build logs
  pnpm exec blogwright history production
  pnpm exec blogwright logs <hash> production

  # Roll back to a previous release hash
  pnpm exec blogwright rollback <hash> production

  # Tear down analytics BEFORE ever tearing down a site stack:
  pnpm exec blogwright analytics destroy staging --yes
  pnpm exec blogwright destroy staging --yes
  ```
