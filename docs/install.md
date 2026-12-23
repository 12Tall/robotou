# Installing robotou

This guide covers:
- installing robotou;
- what it downloads later, and how it asks first;
- setting everything up on a machine without internet: robotou, a host's robotou server, and the
  language servers.

## Install

Linux (x86_64, arm64), into `~/.local/bin`:

```sh
curl -fsSL https://raw.githubusercontent.com/12Tall/robotou/main/install.sh | sh
```

Windows (x86_64, PowerShell), into `%LOCALAPPDATA%\Programs\robotou`:

```powershell
irm https://raw.githubusercontent.com/12Tall/robotou/main/install.ps1 | iex
```

Both scripts:
- install the latest stable release, after checking its SHA-256;
- put robotou on your PATH, and install shell completion.

`ROBOTOU_INSTALL_DIR=<folder>` installs elsewhere. `ROBOTOU_NO_MODIFY_PATH=1` leaves PATH,
startup files and completion alone.

On Linux with glibc, the GNU package supports the desktop and the terminal.
The installer adds `applications/robotou.desktop` and `icons/hicolor/256x256/apps/robotou.png`
under `$XDG_DATA_HOME` (default `~/.local/share`). Search for **robotou** in the application menu.
The launcher uses the full executable path. Run the installer again if you move the binary.
Set `ROBOTOU_NO_DESKTOP=1` to leave both files untouched. The static musl packages include the
terminal and SSH server and skip desktop integration. Updates keep the installed libc variant.

Update later with `robotou update`, or **Help › Check for updates…**. That window lists what
changed before you install.

## Uninstall

Save your work, unmount drives and quit Robotou. To also remove the local terminal server,
run `robotou server uninstall` first. It stops that server's terminals and jobs.
The commands below only remove the local client. They also work with a v0.9.2 installation.

macOS and Linux

```sh
curl -fsSL https://raw.githubusercontent.com/12Tall/robotou/main/install.sh | sh -s -- --uninstall
```

Windows PowerShell

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/12Tall/robotou/main/install.ps1))) -Uninstall
```

For offline use, copy the current [install.sh](https://github.com/12Tall/robotou/blob/main/install.sh)
or [install.ps1](https://github.com/12Tall/robotou/blob/main/install.ps1) from the main branch.
The scripts bundled with v0.9.2 predate this option. Run `sh install.sh --uninstall` or
`.\install.ps1 -Uninstall` from the script directory. No archive or network is required.

- Reuse the same `ROBOTOU_INSTALL_DIR` for custom installs. Set `ROBOTOU_NO_MODIFY_PATH=1`
  to leave PATH, shell profiles and completions alone.
- By default, the script removes Robotou's marked PATH and completion lines and generated
  completion files. Check linked profiles manually. Windows keeps custom or shared folders
  on PATH and drops the default folder only when empty.
- Settings, saved sessions, credentials, project files and remote servers stay in place.
  Open a new terminal after uninstalling.

## What robotou downloads, and when it asks

Nothing is downloaded until you agree. The one exception is a check that only asks GitHub what
the newest build is.

| What | When | What happens | Setting |
| --- | --- | --- | --- |
| robotou itself | at most once a day, at start (release builds only) | Only the newest build's name is fetched, and the status line says when a newer one is out. **Help › Check for updates** lists what changed, and installs only when you agree. | `[update] check = false` turns the check off. `auto = true` installs without asking. |
| A host's robotou server | connecting to a host that has none, or one too old for this robotou | The confirm box asks before anything is uploaded. | — |
| A host's robotou server | connecting to a host whose server is older than the newest build | The confirm box offers the upgrade, and the folder opens either way. Answering no leaves it alone until robotou restarts. | `[update] server = "ask"` (default), `"always"` (upgrade without asking when the server runs no terminals), or `"never"` |
| A language server | discovery of missing servers in a project | **Allow** or **Do not download** saves the project choice. **Later** defers it. Change it with `lsp project`. | `[lsp] install = "ask"` (default), `"always"` or `"never"`; `[lsp.<language>] install = false` |

All of these settings live in **Settings**, or in the `config.toml` in robotou's config folder.

## Without internet

Fetch everything on a machine that has internet, copy it over, and install from the copies.
Nothing then needs to reach GitHub, npm or Go's module proxy.

On the offline machine, it also helps to stop robotou asking for things it cannot fetch:

```toml
[update]
check = false
server = "never"

[lsp]
install = "never"
```

### robotou

From the [latest stable release](https://github.com/12Tall/robotou/releases/latest), download:
- the archive for the offline machine:

  | Platform | Archive |
  | --- | --- |
  | Linux x86_64 desktop and terminal | `robotou-x86_64-unknown-linux-gnu.tar.gz` |
  | Linux arm64 desktop and terminal | `robotou-aarch64-unknown-linux-gnu.tar.gz` |
  | Linux x86_64 static terminal and server | `robotou-x86_64-unknown-linux-musl.tar.gz` |
  | Linux arm64 static terminal and server | `robotou-aarch64-unknown-linux-musl.tar.gz` |
  | Windows x86_64 | `robotou-x86_64-pc-windows-msvc.zip` |

- `SHA256SUMS`;
- `install.sh` (Linux) or `install.ps1` (Windows).

Keep the three files together in one folder, then run:

```sh
sh install.sh robotou-x86_64-unknown-linux-gnu.tar.gz
```

```powershell
powershell -ExecutionPolicy Bypass -File install.ps1 robotou-x86_64-pc-windows-msvc.zip
```

The script then:
1. checks the archive against `SHA256SUMS`: if it does not match, nothing is installed. Without
   `SHA256SUMS` beside it, the script says it could not check, and goes on.
2. runs the new robotou before installing it.

To update an installed robotou the same way:

```sh
robotou update --check --from robotou-x86_64-unknown-linux-gnu.tar.gz   # only checks it
robotou update --from robotou-x86_64-unknown-linux-gnu.tar.gz
```

### A host's robotou server

A host needs robotou's server for remote workspaces. Use the host's Linux musl build:
`robotou-x86_64-unknown-linux-musl.tar.gz`, or `robotou-aarch64-unknown-linux-musl.tar.gz` on
arm64. Copy it, with `SHA256SUMS`, onto **your** machine (not the host), then run in robotou:

```
remote server install --from /path/to/robotou-x86_64-unknown-linux-musl.tar.gz
```

robotou checks the archive and uploads the server over SSH. The host needs no internet either.

### Language servers

Managed language servers default to `<data_dir>/lsp` on each host. To use
a different directory, set `[lsp] install_root` to an absolute path in the
executing user's config and restart that host's server. See
[Language servers](usage.md#language-servers) for details.

For an online host deployment, `remote server install --lsp rust,python` optionally installs
missing language tools after installing or upgrading robotou. An upgrade ends hosted terminals.
For a host already running robotou, open a remote folder and use `lsp install python` instead.
The installation is shared by that user's projects on that host; no per-project install is needed.
The offline `--from` option cannot be combined with `--lsp`.

robotou uses a server it finds on the PATH before installing its own. Without internet, put each
server on the PATH of the machine where it runs: your machine for local folders, or the host for
a remote workspace (the PATH a login shell sees there).

You can also point robotou at a server directly in `config.toml`, with a full path:

```toml
[lsp.python]
command = ["/opt/robotou-servers/node_modules/.bin/pyright-langserver", "--stdio"]
```

**npm servers** (Python, TypeScript/JavaScript, JSON, HTML, CSS, YAML, Bash, Dockerfile):
1. On a connected machine of the same OS family (Linux for Linux, Windows for Windows), run the
   `npm install` command below. It puts every npm server into one `robotou-servers` folder.
2. Copy that folder to the offline machine.
3. Put its `node_modules/.bin` on the PATH.

The servers are plain JavaScript, so they also run on another CPU. They need Node.js 18 or newer
on the offline machine: copy its archive from <https://nodejs.org/en/download> and put its `bin`
folder (or, on Windows, its folder) on the PATH.

**Go servers** (Go, SQL): build them on a connected machine with Go for the offline machine's
platform. The commands below are for Linux x86_64; set `GOOS`/`GOARCH` to `windows`, `arm64` and
so on for others. Then copy the binaries from `$(go env GOPATH)/bin` (or `bin/<os>_<arch>`) onto
the PATH.

**Release servers** (Rust, C/C++, TOML, Markdown, Lua, Zig): download the file for the platform
from the links below, unpack it, and put the program on the PATH.
- Some downloads are a single compressed program, `.gz`: unpack it with `gunzip`, then
  `chmod +x` it.
- `clangd` and `lua-language-server` must stay in their unpacked folders, which hold files they
  need: put the folder's `bin` on the PATH.

**Java and C#** are never installed by robotou. Install Eclipse JDT LS (with a Java runtime) or
OmniSharp (with .NET) yourself.

These are the versions robotou installs, so a copy of them behaves the same as robotou's own:

<!-- language servers: generated -->
| Server | Version | For | How robotou installs it |
| --- | --- | --- | --- |
| pyright | 1.1.396 | python | npm: `pyright@1.1.396` |
| typescript-language-server | 4.3.3 | typescript, javascript | npm: `typescript-language-server@4.3.3` with `typescript@5.7.3` |
| vscode-langservers-extracted | 4.10.0 | json, html, css | npm: `vscode-langservers-extracted@4.10.0` |
| yaml-language-server | 1.17.0 | yaml | npm: `yaml-language-server@1.17.0` |
| bash-language-server | 5.4.3 | bash | npm: `bash-language-server@5.4.3` |
| dockerfile-language-server-nodejs | 0.14.0 | dockerfile | npm: `dockerfile-language-server-nodejs@0.14.0` |
| gopls | v0.18.1 | go | go: `golang.org/x/tools/gopls@v0.18.1` |
| sqls | v0.2.28 | sql | go: `github.com/sqls-server/sqls@v0.2.28` |
| rust-analyzer | 2026-12-07 | rust | a release download (below) |
| taplo | 0.10.0 | toml | a release download (below) |
| marksman | 2026-02-08 | markdown | a release download (below) |
| clangd | 23.1.0 | c, cpp | a release download (below) |
| lua-language-server | 3.19.2 | lua | a release download (below) |
| PowerShellEditorServices | 4.7.0 | powershell | a release download (below) |
| jdtls | — | java | not installed by robotou |
| omnisharp | — | csharp | not installed by robotou |
| zls | 0.17.0 | zig | a release download (below) |

The npm servers, all in one folder (on a machine of the same OS family):

```sh
npm install --prefix robotou-servers \
  pyright@1.1.396 \
  typescript-language-server@4.3.3 \
  typescript@5.7.3 \
  vscode-langservers-extracted@4.10.0 \
  yaml-language-server@1.17.0 \
  bash-language-server@5.4.3 \
  dockerfile-language-server-nodejs@0.14.0
```

The Go servers, built for the offline machine's platform:

```sh
GOOS=linux GOARCH=amd64 go install golang.org/x/tools/gopls@v0.18.1
GOOS=linux GOARCH=amd64 go install github.com/sqls-server/sqls@v0.2.28
```

The release downloads, by platform (robotou checks each against its SHA-256):

- **rust-analyzer** 2026-12-07: [Linux x86_64](https://github.com/rust-lang/rust-analyzer/releases/download/2026-12-07/rust-analyzer-x86_64-unknown-linux-gnu.gz) · [Linux arm64](https://github.com/rust-lang/rust-analyzer/releases/download/2026-12-07/rust-analyzer-aarch64-unknown-linux-gnu.gz) · [Windows x86_64](https://github.com/rust-lang/rust-analyzer/releases/download/2026-12-07/rust-analyzer-x86_64-pc-windows-msvc.zip) · [Windows arm64](https://github.com/rust-lang/rust-analyzer/releases/download/2026-12-07/rust-analyzer-aarch64-pc-windows-msvc.zip) · [macOS arm64](https://github.com/rust-lang/rust-analyzer/releases/download/2026-12-07/rust-analyzer-aarch64-apple-darwin.gz)
- **taplo** 0.10.0: [Linux x86_64](https://github.com/tamasfe/taplo/releases/download/0.10.0/taplo-linux-x86_64.gz) · [Linux arm64](https://github.com/tamasfe/taplo/releases/download/0.10.0/taplo-linux-aarch64.gz) · [Windows x86_64](https://github.com/tamasfe/taplo/releases/download/0.10.0/taplo-windows-x86_64.zip) · [Windows arm64](https://github.com/tamasfe/taplo/releases/download/0.10.0/taplo-windows-aarch64.zip) · [macOS arm64](https://github.com/tamasfe/taplo/releases/download/0.10.0/taplo-darwin-aarch64.gz)
- **marksman** 2026-02-08: [Linux x86_64](https://github.com/artempyanykh/marksman/releases/download/2026-02-08/marksman-linux-x64) · [Linux arm64](https://github.com/artempyanykh/marksman/releases/download/2026-02-08/marksman-linux-arm64) · [Windows x86_64](https://github.com/artempyanykh/marksman/releases/download/2026-02-08/marksman.exe) · [Windows arm64](https://github.com/artempyanykh/marksman/releases/download/2026-02-08/marksman.exe) · [macOS arm64](https://github.com/artempyanykh/marksman/releases/download/2026-02-08/marksman-macos)
- **clangd** 23.1.0: [Linux x86_64](https://github.com/clangd/clangd/releases/download/23.1.0/clangd-linux-23.1.0.zip) · [Windows x86_64](https://github.com/clangd/clangd/releases/download/23.1.0/clangd-windows-23.1.0.zip) · [macOS arm64](https://github.com/clangd/clangd/releases/download/23.1.0/clangd-mac-23.1.0.zip)
- **lua-language-server** 3.19.2: [Linux x86_64](https://github.com/LuaLS/lua-language-server/releases/download/3.19.2/lua-language-server-3.19.2-linux-x64.tar.gz) · [Linux arm64](https://github.com/LuaLS/lua-language-server/releases/download/3.19.2/lua-language-server-3.19.2-linux-arm64.tar.gz) · [Windows x86_64](https://github.com/LuaLS/lua-language-server/releases/download/3.19.2/lua-language-server-3.19.2-win32-x64.zip) · [macOS arm64](https://github.com/LuaLS/lua-language-server/releases/download/3.19.2/lua-language-server-3.19.2-darwin-arm64.tar.gz)
- **PowerShellEditorServices** 4.7.0: [Linux x86_64](https://github.com/PowerShell/PowerShellEditorServices/releases/download/v4.7.0/PowerShellEditorServices.zip) · [Linux arm64](https://github.com/PowerShell/PowerShellEditorServices/releases/download/v4.7.0/PowerShellEditorServices.zip) · [Windows x86_64](https://github.com/PowerShell/PowerShellEditorServices/releases/download/v4.7.0/PowerShellEditorServices.zip) · [Windows arm64](https://github.com/PowerShell/PowerShellEditorServices/releases/download/v4.7.0/PowerShellEditorServices.zip) · [macOS arm64](https://github.com/PowerShell/PowerShellEditorServices/releases/download/v4.7.0/PowerShellEditorServices.zip)
- **zls** 0.17.0: [Windows arm64](https://github.com/zigtools/zls/releases/download/0.17.0/zls-aarch64-windows.zip)
<!-- end generated -->

To check what robotou found, type `lsp` in the command line, or click the language in the status
line. It lists each language's server and its state.
