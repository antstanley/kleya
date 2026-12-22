import { CfnOutput, Duration, RemovalPolicy, Stack, type StackProps } from "aws-cdk-lib";
import * as acm from "aws-cdk-lib/aws-certificatemanager";
import * as cloudfront from "aws-cdk-lib/aws-cloudfront";
import * as origins from "aws-cdk-lib/aws-cloudfront-origins";
import * as iam from "aws-cdk-lib/aws-iam";
import * as route53 from "aws-cdk-lib/aws-route53";
import * as targets from "aws-cdk-lib/aws-route53-targets";
import * as s3 from "aws-cdk-lib/aws-s3";
import type { Construct } from "constructs";

export const REGION = "us-east-1";
export const DOMAIN_NAME = "dl.kleya.dev";
export const DEFAULT_ZONE_NAME = "kleya.dev";
export const UPLOAD_ROLE_NAME = "kleya-downloads-upload";
export const REPO = "antstanley/kleya";
export const OIDC_HOST = "token.actions.githubusercontent.com";
export const ACCOUNT_ID_PATTERN = /^\d{12}$/;

export function validateAccountId(account: string): string {
  if (!ACCOUNT_ID_PATTERN.test(account)) {
    throw new Error(
      `AWS account ID must be a 12-digit numeric string (got ${JSON.stringify(account)}). Pass -c account=<12-digit-id> or set CDK_DEFAULT_ACCOUNT.`,
    );
  }
  return account;
}

export function bucketNameForAccount(account: string): string {
  const valid = validateAccountId(account);
  return `kleya-downloads-${valid}`;
}

export interface DownloadsStackProps extends StackProps {
  /** 12-digit AWS account ID hosting the downloads bucket and Route 53 zone. */
  account: string;
  /** Route 53 hosted zone ID for `kleya.dev` (lives in this account). */
  hostedZoneId: string;
  /** DNS zone name (defaults to `kleya.dev`). */
  zoneName?: string;
  /**
   * Whether to create the GitHub Actions OIDC identity provider in IAM.
   * Defaults to `false`, importing the existing provider created by
   * `blogwright bootstrap production` because AWS rejects duplicate OIDC URLs.
   */
  createOidcProvider?: boolean;
}

export class DownloadsStack extends Stack {
  constructor(scope: Construct, id: string, props: DownloadsStackProps) {
    const account = validateAccountId(props.account);
    const hostedZoneId = props.hostedZoneId.trim();
    const zoneName = (props.zoneName ?? DEFAULT_ZONE_NAME).trim();
    if (!hostedZoneId) {
      throw new Error("hostedZoneId must be a non-empty Route 53 hosted zone ID");
    }
    if (!zoneName) {
      throw new Error("zoneName must be a non-empty DNS zone name");
    }

    super(scope, id, {
      ...props,
      env: {
        account,
        region: REGION,
        ...props.env,
      },
    });

    const zone = route53.HostedZone.fromHostedZoneAttributes(this, "Zone", {
      hostedZoneId,
      zoneName,
    });

    const bucket = new s3.Bucket(this, "Bucket", {
      bucketName: bucketNameForAccount(account),
      blockPublicAccess: s3.BlockPublicAccess.BLOCK_ALL,
      enforceSSL: true,
      versioned: true,
      encryption: s3.BucketEncryption.S3_MANAGED,
      objectOwnership: s3.ObjectOwnership.BUCKET_OWNER_ENFORCED,
      removalPolicy: RemovalPolicy.RETAIN,
    });

    const certificate = new acm.Certificate(this, "Certificate", {
      domainName: DOMAIN_NAME,
      validation: acm.CertificateValidation.fromDns(zone),
    });

    const headers = new cloudfront.ResponseHeadersPolicy(this, "Headers", {
      responseHeadersPolicyName: "kleya-downloads-security",
      securityHeadersBehavior: {
        strictTransportSecurity: {
          accessControlMaxAge: Duration.days(365),
          includeSubdomains: true,
          override: true,
        },
        contentTypeOptions: { override: true },
      },
    });

    const distribution = new cloudfront.Distribution(this, "Distribution", {
      comment: "kleya-downloads",
      domainNames: [DOMAIN_NAME],
      certificate,
      minimumProtocolVersion: cloudfront.SecurityPolicyProtocol.TLS_V1_2_2021,
      httpVersion: cloudfront.HttpVersion.HTTP2_AND_3,
      defaultBehavior: {
        origin: origins.S3BucketOrigin.withOriginAccessControl(bucket),
        viewerProtocolPolicy: cloudfront.ViewerProtocolPolicy.REDIRECT_TO_HTTPS,
        allowedMethods: cloudfront.AllowedMethods.ALLOW_GET_HEAD,
        // Honors the Cache-Control the uploader sets: immutable versioned objects
        // for a year, latest pointers and root installers for 60 seconds.
        cachePolicy: cloudfront.CachePolicy.CACHING_OPTIMIZED,
        responseHeadersPolicy: headers,
        compress: false,
      },
    });

    const recordTarget = route53.RecordTarget.fromAlias(new targets.CloudFrontTarget(distribution));
    new route53.ARecord(this, "Alias", {
      zone,
      recordName: DOMAIN_NAME,
      target: recordTarget,
    });
    new route53.AaaaRecord(this, "AliasIpv6", {
      zone,
      recordName: DOMAIN_NAME,
      target: recordTarget,
    });

    const provider = props.createOidcProvider
      ? new iam.OpenIdConnectProvider(this, "GithubProvider", {
          url: `https://${OIDC_HOST}`,
          clientIds: ["sts.amazonaws.com"],
        })
      : iam.OpenIdConnectProvider.fromOpenIdConnectProviderArn(
          this,
          "GithubProvider",
          `arn:aws:iam::${account}:oidc-provider/${OIDC_HOST}`,
        );

    const role = new iam.Role(this, "UploadRole", {
      roleName: UPLOAD_ROLE_NAME,
      description: "Release workflow upload to the kleya download bucket",
      maxSessionDuration: Duration.hours(1),
      assumedBy: new iam.WebIdentityPrincipal(provider.openIdConnectProviderArn, {
        StringEquals: {
          [`${OIDC_HOST}:aud`]: "sts.amazonaws.com",
          [`${OIDC_HOST}:sub`]: `repo:${REPO}:environment:downloads`,
        },
        StringLike: {
          [`${OIDC_HOST}:job_workflow_ref`]: `${REPO}/.github/workflows/release.yml@refs/tags/v*.*.*`,
        },
      }),
    });

    // PutObject only: no delete, no list, no CloudFront or IAM access.
    role.addToPolicy(
      new iam.PolicyStatement({
        actions: ["s3:PutObject"],
        resources: [
          bucket.arnForObjects("releases/*"),
          bucket.arnForObjects("latest.json"),
          bucket.arnForObjects("latest-prerelease.json"),
          bucket.arnForObjects("install.sh"),
          bucket.arnForObjects("install.sh.sigstore.bundle"),
          bucket.arnForObjects("install-skill.sh"),
          bucket.arnForObjects("install-skill.sh.sigstore.bundle"),
        ],
      }),
    );

    new CfnOutput(this, "DistributionDomain", { value: distribution.distributionDomainName });
    new CfnOutput(this, "UploadRoleArn", { value: role.roleArn });
    new CfnOutput(this, "BucketName", { value: bucket.bucketName });
    new CfnOutput(this, "DownloadUrl", { value: `https://${DOMAIN_NAME}` });
  }
}
