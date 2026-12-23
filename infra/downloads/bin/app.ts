import { App } from "aws-cdk-lib";
import {
  DEFAULT_ZONE_NAME,
  DownloadsStack,
  REGION,
  validateAccountId,
} from "../lib/downloads-stack.ts";

function parseBooleanContext(raw: unknown, key: string): boolean {
  if (raw === undefined || raw === null || raw === "") {
    return false;
  }
  if (typeof raw === "boolean") {
    return raw;
  }
  if (raw === "true") {
    return true;
  }
  if (raw === "false") {
    return false;
  }
  throw new Error(`Context '${key}' must be "true" or "false" (got ${JSON.stringify(raw)})`);
}

const app = new App();
const accountRaw = String(
  app.node.tryGetContext("account") || process.env.CDK_DEFAULT_ACCOUNT || "",
).trim();
const hostedZoneId = String(app.node.tryGetContext("hostedZoneId") ?? "").trim();
const zoneName = String(app.node.tryGetContext("zoneName") || DEFAULT_ZONE_NAME).trim();
const createOidcProvider = parseBooleanContext(
  app.node.tryGetContext("createOidcProvider"),
  "createOidcProvider",
);

const account = validateAccountId(accountRaw);
if (!hostedZoneId || !zoneName) {
  throw new Error(
    "Pass -c account=<12-digit-id> -c hostedZoneId=<zone-id> (and optionally -c zoneName=kleya.dev -c createOidcProvider=true|false) to cdk",
  );
}

new DownloadsStack(app, "KleyaDownloads", {
  env: { account, region: REGION },
  account,
  hostedZoneId,
  zoneName,
  createOidcProvider,
});
