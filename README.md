# Lantern Vector

A vector illustration app for Windows: paths, brushes, gradients, live effects, typography, SVG and
PDF import/export. Part of the [Lantern](https://github.com/Bluetwinklez/lantern) apps.

Download the installer from [Releases](https://github.com/Bluetwinklez/lantern-vector/releases) and check
it against `SHA256SUMS.txt`. The builds are not code-signed, so Windows asks before running them.

## Updates and automation

The stable desktop app checks online at startup only if you enable **Check for Updates at Startup**
in Preferences under General. **Help → Check for Updates** runs a manual check.

The `mcp` and `run` CLI commands now confine file reads and writes to the working directory by
default. Use explicit automation roots for scripts that need other folders, or pass
`--unrestricted` to opt out. MCP runs headless when confined. Use `mcp --unrestricted` to connect to
the desktop app, where the app applies its own agent access settings.

## Origin and licence

This is a modified version of an open-source project, licensed MIT OR Apache-2.0
(`LICENSE-MIT`, `LICENSE-APACHE`). The original copyright and third-party notices are kept in
`NOTICE`, `ASSETS.md`, `licenses/` and `contributors/`; `NOTICE` describes what was changed.
Lantern is not affiliated with or endorsed by the original authors.

Shared code: [lantern-libs](https://github.com/Bluetwinklez/lantern-libs), which also holds the
script that produces this tree from an upstream release (`rename/`).
