![jless logo and mascot](https://raw.githubusercontent.com/PaulJuliusMartinez/jless/master/logo/text-logo-with-mascot.svg)

[`jless`](https://jless.io) is a command-line JSON viewer. Use it as a
replacement for whatever combination of `less`, `jq`, `cat` and your
editor you currently use for viewing JSON files. It is written in Rust
and can be installed as a single standalone binary.

[![ci](https://github.com/PaulJuliusMartinez/jless/actions/workflows/ci.yml/badge.svg?branch=master&event=push)](https://github.com/PaulJuliusMartinez/jless/actions/workflows/ci.yml)

### Features

- Clean syntax highlighted display of JSON data, omitting quotes around
  object keys, closing object and array delimiters, and trailing commas.
- Expand and collapse objects and arrays so you can see both the high-
  and low-level structure of the data.
- A wealth of vim-inspired movement commands for efficiently moving
  around and viewing data.
- Full regex-based search for finding exactly the data you're looking
  for.
- [jq](https://jqlang.org) filters, to view only the data you need.
- Exact path jumps, depth-based folding, and back/forward jump history.

`jless` currently supports macOS and Linux. Windows support is planned.

## Installation

You can install `jless` using various package managers:

| Operating System / Package Manager | Command |
| ---------------------------------- | ------- |
| macOS - [HomeBrew](https://formulae.brew.sh/formula/jless) | `brew install jless`      |
| macOS - [MacPorts](https://ports.macports.org/port/jless/) | `sudo port install jless` |
| Linux - [HomeBrew](https://formulae.brew.sh/formula/jless) | `brew install jless`      |
| [Arch Linux](https://archlinux.org/packages/extra/x86_64/jless/)     | `pacman -S jless`         |
| [Void Linux](https://github.com/void-linux/void-packages/tree/master/srcpkgs/jless) | `sudo xbps-install jless` |
| [NetBSD](https://pkgsrc.se/textproc/jless/)                | `pkgin install jless`     |
| [FreeBSD](https://freshports.org/textproc/jless/)          | `pkg install jless`       |
| From source (Requires [Rust toolchain](https://www.rust-lang.org/tools/install))       | `cargo install jless`       |

The [releases](https://github.com/PaulJuliusMartinez/jless/releases)
page also contains links to binaries for various architectures.

## Dependencies

Clipboard support is enabled by default. On Linux, `jless` uses arboard's
native Wayland data-control backend when available and its Rust x11rb backend
for X11. No X11 development libraries are required to build from source.

Native arboard clipboard support is preferred when available; if it cannot
initialize or set text, copy commands fall back to OSC 52 terminal clipboard
support.

To build without native arboard clipboard support, disable the default features.
OSC 52 terminal clipboard support remains available:

```
cargo install jless --no-default-features
```

## Usage

`jless` accepts a filename, `-`, or input from stdin. When stdout is a
terminal, piped input is read through EOF and then opened in the interactive
viewer. When stdout is redirected, JSON is pretty-printed and YAML is passed
through unchanged.

Use `:goto <path>` for an exact tree path, `:fold <depth>` to set a uniform
folding depth, and `[` or `]` to move through explicit jump history.

Press `|` to filter the input with a [jq](https://jqlang.org) filter, such as
`.users[] | select(.age > 30)`, and view the results. Press `|` again to edit
the filter, or run `:query` to go back to the input. `jless` includes the
[jaq](https://github.com/01mf02/jaq) interpreter, so `jq` does not need to be
installed.

### MCP server (for AI agents)

`jless --mcp` runs a [Model Context Protocol](https://modelcontextprotocol.io)
server over stdin/stdout, so an AI agent can explore large JSON and YAML files
without loading them into its context. Every tool takes a `file`, and paths use
the same syntax as `:goto` (`.users[0].name`, `.items[-1]`).

- `outline`: show the structure of a file or path, with sizes and string previews.
- `schema`: infer the merged shape of a value, e.g. the fields of every record in a large array.
- `search`: find keys and/or values by text or regex, returning paths.
- `get`: return exact values for one or more paths.
- `query`: run a jq filter to select, aggregate, or reshape data.

Add it to an MCP client's configuration:

```json
{"mcpServers": {"jless": {"command": "jless", "args": ["--mcp"]}}}
```

or, for Claude Code:

```
claude mcp add jless -- jless --mcp
```

## Website

[jless.io](https://jless.io) is the official website for `jless`. Code
for the website is contained separately on the
[`website`](https://github.com/PaulJuliusMartinez/jless/tree/website) branch.

## Logo

The mascot of the `jless` project is Jules the jellyfish.

<img style="width: 250px;" alt="jless mascot" src="https://raw.githubusercontent.com/PaulJuliusMartinez/jless/master/logo/mascot.svg">

Art for Jules was created by
[`annatgraphics`](https://www.fiverr.com/annatgraphics).

## License

`jless` is released under the [MIT License](https://github.com/PaulJuliusMartinez/jless/blob/master/LICENSE).
