# Kleya Downloads Infrastructure (`dl.kleya.dev`)

AWS CDK stack that provisions the immutable release download host at `https://dl.kleya.dev` in `us-east-1` (`kleya-sandbox` account):

- **S3 bucket** (`kleya-downloads-<account>`): `BLOCK_ALL`, TLS-only (`enforceSSL`), versioned, `S3_MANAGED` encryption, `BUCKET_OWNER_ENFORCED`, `RemovalPolicy.RETAIN`.
- **ACM certificate**: `dl.kleya.dev` with DNS validation in the `kleya.dev` Route 53 hosted zone.
- **CloudFront distribution**: Origin Access Control (OAC) to S3, `TLSv1.2_2021`, HTTP/2 + HTTP/3, HTTPS redirect, `GET`/`HEAD` only, `CACHING_OPTIMIZED` (honoring `Cache-Control` headers set by the release workflow), compression disabled, and HSTS (365d + subdomains) + `X-Content-Type-Options: nosniff` headers.
- **Route 53 alias records**: `A` and `AAAA` for `dl.kleya.dev`.
- **IAM OIDC upload role** (`kleya-downloads-upload`): trusted strictly by GitHub Actions OIDC for `repo:antstanley/kleya:environment:downloads` running `.github/workflows/release.yml@refs/tags/v*.*.*`, granted `s3:PutObject` **only** on:
  - `releases/*`
  - `latest.json`
  - `latest-prerelease.json`
  - `install.sh`
  - `install.sh.sigstore.bundle`
  - `install-skill.sh`
  - `install-skill.sh.sigstore.bundle`

## Prerequisites

1. AWS account `kleya-sandbox` with a Route 53 hosted zone for `kleya.dev`.
2. AWS CDK bootstrapped in `us-east-1`:
   ```bash
   pnpm --dir infra/downloads exec cdk bootstrap --profile kleya-sandbox aws://827035358615/us-east-1
   ```
3. GitHub Actions OIDC identity provider (`token.actions.githubusercontent.com`) in IAM:
   - By default, this stack **imports** the existing provider created by `blogwright bootstrap production` (AWS rejects creating a second provider for the same URL).
   - If the account does not have the provider yet, pass `-c createOidcProvider=true`.

## Local checks & synthesis

```bash
pnpm install --frozen-lockfile
pnpm infra:downloads:check
```

## Deploy to `kleya-sandbox`

```bash
pnpm --dir infra/downloads exec cdk deploy --profile kleya-sandbox \
  -c account=827035358615 \
  -c hostedZoneId=Z084875113PBUSM4EK8OK
```

Add `-c createOidcProvider=true` only on an account that does not already have `token.actions.githubusercontent.com` configured in IAM.

## Configure the GitHub `downloads` environment

After `cdk deploy`, copy the stack outputs into the GitHub repository's **`downloads`** environment variables (Settings → Environments → `downloads` → Environment variables):

| Variable                 | Source stack output |
| ------------------------ | ------------------- |
| `AWS_DOWNLOADS_ROLE_ARN` | `UploadRoleArn`     |
| `AWS_DOWNLOADS_BUCKET`   | `BucketName`        |

Restrict the `downloads` environment deployment branches/tags to release tags (`v*.*.*`). `.github/workflows/release.yml` fails fast with a pointer to this file if either variable is unset.
