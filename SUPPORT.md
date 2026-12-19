# Getting Help with Locus

Locus pins each coding-agent session to one Binding, so wrong-account action is blocked at the gate. This page says where to take a question, bug, or report.

## Start here

- **Install and first run:** [README.md](./README.md#get-started) and [docs/copy-paste.md](./docs/copy-paste.md) (runnable command blocks).
- **Policy rules and approvals:** [docs/policy.md](./docs/policy.md).
- **Onboarding multiple clients and tenants:** [docs/onboarding.md](./docs/onboarding.md).
- **Doc index:** [docs/README.md](./docs/README.md).
- **Coding agents:** [llms.txt](./llms.txt) is the agent index, and [AGENTS.md](./AGENTS.md) holds the rules agents follow in this repository.

### MCP client setup: one path

1. If Locus already knows your client, run `locus setup --client <name>`.
2. If your client is not listed, run `locus setup --client generic`.
3. Paste the printed block into that client's MCP settings. Locus writes nothing in generic mode.

Known client examples:

```bash
locus setup --client claude
locus setup --client cursor
locus setup --client codex
locus setup --client gemini
locus setup --client grok
locus setup --client generic
```

For provider tools, use the supervised entry in [docs/mcp.md](./docs/mcp.md). For machine-readable output, add `--json`; the schema is documented in [docs/agent-contract.md](./docs/agent-contract.md).

## Questions and bugs

- **Questions about using Locus** go to [GitHub Discussions](https://github.com/ashlrai/locus/discussions). Search for an answer or post in Q&A. Agents can search and post with the [Discussions GraphQL API](https://docs.github.com/en/graphql/guides/using-the-graphql-api-for-discussions).
- **Bug reports:** open an issue with the [bug report form](https://github.com/ashlrai/locus/issues/new?template=bug_report.yml). Include the Locus version, platform, the command you ran, and the output with secrets removed.
- **Feature requests:** use the [feature request form](https://github.com/ashlrai/locus/issues/new?template=feature_request.yml).

Never paste credentials, `phm:` or `env:` values, seal material, or `~/.locus` contents into an issue, a pull request, or a discussion. Redact them first.

## Security problems

Report security problems privately by following [SECURITY.md](./SECURITY.md).

## Contributing

To build, test, or send a change, read [CONTRIBUTING.md](./CONTRIBUTING.md). Its [Contribute with an agent](./CONTRIBUTING.md#contribute-with-an-agent) section is the shortest path for humans and coding agents alike: fork, one worktree per agent, a throwaway `LOCUS_HOME`, `node scripts/fast-check.mjs` before pushing, and what the required **CI Gate** check runs. Participation in any project space follows the [Code of Conduct](./CODE_OF_CONDUCT.md).
