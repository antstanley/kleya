# Kleya documentation

Start with the [overview](../README.md), then follow [Getting Started](getting-started.md). The same guides are at [`https://kleya.dev`](https://kleya.dev).

## Use Kleya

- [Getting Started](getting-started.md): install Kleya, start or connect your first Node, make your first Space and Library, and update
- [Nodes Guide](nodes.md): remote machines in AWS or of your own, running programs and jobs on them, copying files, and updating and ending them
- [Spaces Guide](spaces.md): encrypted folders that several machines share, with a workspace for each agent
- [Library Guide](library.md): one definition of skills, MCP servers and plugins for your coding agents, and how to use it on your machine and put it on Nodes
- [AWS Setup](aws-setup.md): what Kleya makes in your AWS account with one command, the permissions it needs, and how to remove it
- [Credentials Guide](credentials.md): how to give programs on a Node a login or a secret

## Look something up

- [Configuration Reference](configuration.md): the configuration file, the files that Kleya keeps, and environment variables
- [CLI Reference](cli-reference.md): every `kleya` command, option, default and exit code
- [Troubleshooting](troubleshooting.md): error messages, and what to do about them

## Understand and extend Kleya

- [Architecture](architecture.md): the programs that Kleya consists of, and how they are kept apart
- [Capabilities & Plugins](capabilities.md): adding and removing parts of Kleya, and writing your own
- [Networking & Encryption](networking.md): how machines find each other, and what is encrypted how

## Work on Kleya

- [Contributor Guide](../CONTRIBUTING.md): layout of the repository, tools, coding rules, CI and release process
- [Agent Onboarding](../ONBOARDING.md): a short introduction for coding agents that work on the repository
- [Live AWS E2E Checks](e2e-aws.md): checks against a real AWS account, run by hand
- [Windows Session Bridge (WSL)](../tools/windows-session/README.md): lets `kleya` under WSL read from Windows Credential Manager
- [Specifications](../.specs/README.md): the exact rules and JSON Schemas
