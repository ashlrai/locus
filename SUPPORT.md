# Getting Help with Locus

Locus pins each coding-agent session to one Binding, so wrong-account action is blocked at the gate. This page says where to take a question, bug, or report.

## Start here

- **Install and first run:** [README.md](./README.md#get-started) and [docs/copy-paste.md](./docs/copy-paste.md) (runnable command blocks).
- **Wiring an MCP client** (Claude Code, Cursor, Codex, Gemini CLI, Grok Build, or any other stdio MCP client): run `locus setup --client <name>` when Locus knows the client, or `locus setup --client generic` to print the paste-ready block for any other client. Full steps: [docs/mcp.md](./docs/mcp.md).
- **`--json` output, exit codes, dry-run:** [docs/agent-contract.md](./docs/agent-contract.md).
- **Policy rules and approvals:** [docs/policy.md](./docs/policy.md).
- **Onboarding multiple clients and tenants:** [docs/onboarding.md](./docs/onboarding.md).
- **Doc index:** [docs/README.md](./docs/README.md).
- **Coding agents:** [llms.txt](./llms.txt) is the agent index, and [AGENTS.md](./AGENTS.md) holds the rules agents follow in this repository.

## Questions and bugs

- **Questions about using Locus** go to [GitHub Discussions](https://github.com/ashlrai/locus/discussions). Search for an answer or post in Q&A. Agents can search and post with the [Discussions GraphQL API](https://docs.github.com/en/graphql/guides/using-the-graphql-api-for-discussions).
- **Bug reports:** open an issue with the [bug report form](https://github.com/ashlrai/locus/issues/new?template=bug_report.yml). Include the Locus version, platform, the command you ran, and the output with secrets removed.
- **Feature requests:** use the [feature request form](https://github.com/ashlrai/locus/issues/new?template=feature_request.yml).

Never paste credentials, `phm:` or `env:` values, seal material, or `~/.locus` contents into an issue, a pull request, or a discussion. Redact them first.

## Security problems

Report security problems privately by following [SECURITY.md](./SECURITY.md).

## Contributing

To build, test, or send a change, read [CONTRIBUTING.md](./CONTRIBUTING.md). Its [Contribute with an agent](./CONTRIBUTING.md#contribute-with-an-agent) section is the shortest path for humans and coding agents alike: fork, one worktree per agent, a throwaway `LOCUS_HOME`, `node scripts/fast-check.mjs` before pushing, and what the required **CI Gate** check runs. Participation in any project space follows the [Code of Conduct](./CODE_OF_CONDUCT.md).
