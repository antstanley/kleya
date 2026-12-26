import { App } from "aws-cdk-lib";
import { Match, Template } from "aws-cdk-lib/assertions";
import { describe, expect, it } from "vitest";
import {
  bucketNameForAccount,
  DOMAIN_NAME,
  DownloadsStack,
  REGION,
  UPLOAD_ROLE_NAME,
} from "../lib/downloads-stack.ts";

const TEST_ACCOUNT = "123456789012";
const TEST_ZONE_ID = "Z0000000000TEST";

function synthStack(overrides: Partial<ConstructorParameters<typeof DownloadsStack>[2]> = {}) {
  return Template.fromStack(
    new DownloadsStack(new App(), "Test", {
      env: { account: TEST_ACCOUNT, region: REGION },
      account: TEST_ACCOUNT,
      hostedZoneId: TEST_ZONE_ID,
      zoneName: "kleya.dev",
      ...overrides,
    }),
  );
}

const template = synthStack();

describe("DownloadsStack", () => {
  it("keeps the bucket private, versioned, S3-encrypted, bucket-owner-enforced, TLS-only, and retained", () => {
    template.hasResourceProperties("AWS::S3::Bucket", {
      BucketName: bucketNameForAccount(TEST_ACCOUNT),
      PublicAccessBlockConfiguration: {
        BlockPublicAcls: true,
        BlockPublicPolicy: true,
        IgnorePublicAcls: true,
        RestrictPublicBuckets: true,
      },
      VersioningConfiguration: { Status: "Enabled" },
      BucketEncryption: {
        ServerSideEncryptionConfiguration: [
          { ServerSideEncryptionByDefault: { SSEAlgorithm: "AES256" } },
        ],
      },
      OwnershipControls: {
        Rules: [{ ObjectOwnership: "BucketOwnerEnforced" }],
      },
    });
    template.hasResource("AWS::S3::Bucket", {
      DeletionPolicy: "Retain",
      UpdateReplacePolicy: "Retain",
    });
    template.hasResourceProperties("AWS::S3::BucketPolicy", {
      PolicyDocument: {
        Statement: Match.arrayWith([
          Match.objectLike({
            Effect: "Deny",
            Condition: { Bool: { "aws:SecureTransport": "false" } },
          }),
        ]),
      },
    });
  });

  it("provisions a DNS-validated ACM certificate for dl.kleya.dev", () => {
    template.hasResourceProperties("AWS::CertificateManager::Certificate", {
      DomainName: DOMAIN_NAME,
      ValidationMethod: "DNS",
      DomainValidationOptions: [
        Match.objectLike({
          DomainName: DOMAIN_NAME,
          HostedZoneId: TEST_ZONE_ID,
        }),
      ],
    });
  });

  it("serves through CloudFront with OAC, HTTP/2+3, TLSv1.2_2021, HTTPS redirect, no compression, and security headers", () => {
    template.resourceCountIs("AWS::CloudFront::OriginAccessControl", 1);
    template.hasResourceProperties("AWS::CloudFront::Distribution", {
      DistributionConfig: Match.objectLike({
        Aliases: [DOMAIN_NAME],
        HttpVersion: "http2and3",
        ViewerCertificate: Match.objectLike({
          MinimumProtocolVersion: "TLSv1.2_2021",
        }),
        DefaultCacheBehavior: Match.objectLike({
          ViewerProtocolPolicy: "redirect-to-https",
          AllowedMethods: ["GET", "HEAD"],
          Compress: false,
        }),
      }),
    });
    template.hasResourceProperties("AWS::CloudFront::ResponseHeadersPolicy", {
      ResponseHeadersPolicyConfig: Match.objectLike({
        Name: "kleya-downloads-security",
        SecurityHeadersConfig: Match.objectLike({
          StrictTransportSecurity: {
            AccessControlMaxAgeSec: 31536000,
            IncludeSubdomains: true,
            Override: true,
          },
          ContentTypeOptions: { Override: true },
        }),
      }),
    });
  });

  it("points both IPv4 (A) and IPv6 (AAAA) Route 53 records at the distribution", () => {
    template.hasResourceProperties("AWS::Route53::RecordSet", {
      Name: `${DOMAIN_NAME}.`,
      Type: "A",
      HostedZoneId: TEST_ZONE_ID,
    });
    template.hasResourceProperties("AWS::Route53::RecordSet", {
      Name: `${DOMAIN_NAME}.`,
      Type: "AAAA",
      HostedZoneId: TEST_ZONE_ID,
    });
  });

  it("imports the GitHub OIDC provider by default and scopes the upload role strictly to PutObject on allowed keys", () => {
    template.resourceCountIs("Custom::AWSCDKOpenIdConnectProvider", 0);
    template.resourceCountIs("AWS::IAM::OIDCProvider", 0);

    template.hasResourceProperties("AWS::IAM::Role", {
      RoleName: UPLOAD_ROLE_NAME,
      MaxSessionDuration: 3600,
      AssumeRolePolicyDocument: {
        Statement: [
          Match.objectLike({
            Action: "sts:AssumeRoleWithWebIdentity",
            Principal: {
              Federated: `arn:aws:iam::${TEST_ACCOUNT}:oidc-provider/token.actions.githubusercontent.com`,
            },
            Condition: {
              StringEquals: {
                "token.actions.githubusercontent.com:aud": "sts.amazonaws.com",
                "token.actions.githubusercontent.com:sub":
                  "repo:antstanley/kleya:environment:downloads",
              },
              StringLike: {
                "token.actions.githubusercontent.com:job_workflow_ref":
                  "antstanley/kleya/.github/workflows/release.yml@refs/tags/v*.*.*",
              },
            },
          }),
        ],
      },
    });

    const policies = template.findResources("AWS::IAM::Policy");
    const statements = Object.values(policies).flatMap(
      (p) =>
        (p as { Properties: { PolicyDocument: { Statement: unknown[] } } }).Properties
          .PolicyDocument.Statement,
    ) as { Action: string | string[]; Resource: unknown[] }[];

    expect(statements.map((s) => s.Action)).toEqual(["s3:PutObject"]);

    const suffixes = statements[0].Resource.map((entry) => {
      const joined = (entry as { "Fn::Join": [string, unknown[]] })["Fn::Join"][1];
      return joined[joined.length - 1];
    });
    expect(suffixes).toEqual([
      "/releases/*",
      "/latest.json",
      "/latest-prerelease.json",
      "/install.sh",
      "/install.sh.sigstore.bundle",
      "/install-skill.sh",
      "/install-skill.sh.sigstore.bundle",
    ]);
  });

  it("exports DistributionDomain, UploadRoleArn, BucketName, and DownloadUrl outputs", () => {
    template.hasOutput("DistributionDomain", {});
    template.hasOutput("UploadRoleArn", {});
    template.hasOutput("BucketName", {});
    template.hasOutput("DownloadUrl", { Value: `https://${DOMAIN_NAME}` });
  });

  it("creates the GitHub OIDC provider when createOidcProvider is true", () => {
    const withProvider = synthStack({ createOidcProvider: true });
    const nativeProviders = withProvider.findResources("AWS::IAM::OIDCProvider");
    const customProviders = withProvider.findResources("Custom::AWSCDKOpenIdConnectProvider");
    expect(Object.keys(nativeProviders).length + Object.keys(customProviders).length).toBe(1);

    if (Object.keys(nativeProviders).length === 1) {
      withProvider.hasResourceProperties("AWS::IAM::OIDCProvider", {
        Url: "https://token.actions.githubusercontent.com",
        ClientIdList: ["sts.amazonaws.com"],
      });
    } else {
      withProvider.hasResourceProperties("Custom::AWSCDKOpenIdConnectProvider", {
        Url: "https://token.actions.githubusercontent.com",
        ClientIDList: ["sts.amazonaws.com"],
      });
    }
  });

  it("rejects invalid AWS account IDs", () => {
    for (const bad of ["", "12345", "1234567890123", "12345678901a", "kleya-sandbox"]) {
      expect(
        () =>
          new DownloadsStack(new App(), "Bad", {
            account: bad,
            hostedZoneId: TEST_ZONE_ID,
          }),
      ).toThrow(/12-digit/);
    }
  });
});
