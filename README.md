# desktop-mcp

An MCP server that lets a model see and drive a macOS desktop: take screenshots,
move the mouse, click and drag, type, and press keys. Nine tools over the Model
Context Protocol, in Rust, with no runtime dependencies.

macOS only for now. The input and capture layers are platform code; the protocol
half is portable.

Two routes in: [Releases](https://github.com/sje397/desktop-mcp/releases/latest)
carry an installable `.pkg`, or build it from source in a few minutes — see
Build. Either way you need the two permissions described below.

## Tools

| Tool | What it does |
|---|---|
| `screen_capture` | Screenshot of a whole screen or a region, returned as a downscaled JPEG |
| `get_screen_info` | List the attached screens with their bounds and scale |
| `mouse_move` | Move the cursor |
| `mouse_click` | Click, double-click, or a specific button, at the current or a given position |
| `mouse_drag` | Drag from one point to another over a duration |
| `mouse_scroll` | Scroll the wheel, horizontally or vertically |
| `get_mouse_position` | Read the cursor position |
| `key_tap` | One key, with optional modifiers (shift, control, alt, meta) |
| `type_text` | Type a string, with a per-character delay |

`screen_capture` takes `screen_index`, an optional `region` (in the same logical
pixels `get_screen_info` reports), and `max_width` / `max_height` / `quality`
(defaults 1280, 720, 80). Returns `{"data": "<base64 jpeg>", ...}`.

## Build

Requires a recent stable Rust toolchain. Nothing else.

```bash
git clone https://github.com/sje397/desktop-mcp.git
cd desktop-mcp
./scripts/setup-signing.sh      # once, creates a local signing identity
./scripts/build.sh              # build and sign
```

The binary is `target/release/desktop-mcp`.

`cargo build --release` also works, and produces a server that runs — but it
will not hold a permission grant across a rebuild. The build script exists to
make one thing true that a passing `cargo build` does not: the signature macOS
records your grant against stays the same from one build to the next.

**Why signing matters.** macOS records a privacy grant against the code's
*designated requirement*. For an ad-hoc signed binary — what `cargo build`
produces — that requirement is the build's cdhash, a hash of the code. Rebuild
and the grant stops matching, while the switch in System Settings still reads as
on. The grant is not revoked, it just no longer describes the binary in front of
it, and nothing tells you. Signing with a certificate makes the requirement
`identifier X and certificate leaf Y`, neither of which changes when the code
does.

That needs a self-signed certificate, which `setup-signing.sh` creates in its own
keychain. Its trust step requires a human once:

```bash
./scripts/setup-signing.sh --grant-trust   # one approval prompt per policy
./scripts/setup-signing.sh --verify        # confirm codesign can use it
```

If you skip that, `codesign` answers `no identity found`, which means "not
trusted", not "not present".

`./scripts/build.sh --adhoc` signs without the certificate. It needs no keychain
and cannot prompt, at the cost of a fresh permission grant after every rebuild.

To assemble a release rather than install one, `./scripts/package.sh` writes
`dist/desktop-mcp-<version>.pkg`. It verifies its own output before it will
report success: the payload path, the binary's hash against the one just built,
and a real `tools/list` round trip through the packaged executable.

## Installing a release build

Releases carry
[`desktop-mcp-0.1.0.pkg`](https://github.com/sje397/desktop-mcp/releases/latest). It installs one file and nothing else:

    /usr/local/bin/desktop-mcp

    sudo installer -pkg desktop-mcp-0.1.0.pkg -target /

A double-click does the same thing. The admin password is needed because
`/usr/local/bin` is root-owned, which is also why there is no user-level
install to offer. No launch agent, no daemon, no config: the binary is started
by whatever MCP client you point at it, so read Transports below for the command
line to give it.

The package is not signed with an Apple Developer ID, so Gatekeeper describes it
as being from an unidentified developer. If the installed binary is refused on
first run, clear the flag the download carried:

    xattr -d com.apple.quarantine /usr/local/bin/desktop-mcp

What has been verified about the package: extracting its payload lands exactly
one file, at that path; the landed binary's sha256 equals the one the build just
produced; and it answers an `initialize` / `tools/list` handshake with all nine
tools.

The listing needs a caveat, because `pkgutil --payload-files` names more than
one entry: `./usr/local/bin/._desktop-mcp` appears beside the binary. That is an
AppleDouble member carrying the file's extended attributes — every file this
build creates carries `com.apple.provenance`, which cannot be removed — and it
merges back into the file on extraction rather than landing next to it. The
names in a listing cannot tell a sidecar from an installed file, so the claim is
checked by extracting with `pax` and counting what lands, not by reading the
listing. (`pkgutil --expand-full` is not the instrument here: it materialises
those members as files, which is a property of the extractor.) The one
step not exercised is the installer run itself, which needs root. Each release
lists the package's sha256; `shasum -a 256 desktop-mcp-0.1.0.pkg` should match.

Two permissions are still needed, and they are the same two a locally built
server needs. See below.

## Permissions

Two grants, both in System Settings → Privacy & Security.

**Screen Recording** is required for capture. The failure mode is the reason
this server asks explicitly rather than just trying: a process without the grant
can still call the capture API, and it *succeeds*. You get a real image of the
desktop wallpaper, with no error, nothing in the pixels and nothing in the
metadata to say so. So `screen_capture` preflights, raises the system dialog if
the grant is missing, and returns an error rather than a plausible-looking
wrong answer.

**Accessibility** is required for `rdev` to synthesise input. Without it the
mouse and keyboard tools fail at the point of use.

Two things about granting that catch people out:

- The grant is sampled when the process starts. Grant it, then restart the
  server; a run that was already going will keep answering as it did before.
- macOS attributes the request to the *responsible* process, which for a spawned
  child is usually the parent. If your MCP client launches this over stdio, the
  grant may be recorded against the client rather than the server. Running it as
  its own LaunchAgent (below) removes the ambiguity — and is also the only
  arrangement that works when the client is a system LaunchDaemon, since that
  puts the whole process tree outside the user's GUI session where captures of
  other applications are refused regardless of what is granted.

## Transports

### stdio (default)

The MCP client spawns the server and speaks JSON-RPC over stdin/stdout.

```json
{
  "mcpServers": {
    "desktop": {
      "command": "/absolute/path/to/desktop-mcp",
      "args": []
    }
  }
}
```

Point `command` at the path `build.sh` signed. If you copy the binary elsewhere,
sign the copy (`codesign --force --sign … --identifier …`) — an unsigned copy is
a different client as far as TCC is concerned.

### HTTP

```bash
desktop-mcp --http 127.0.0.1:8777
```

Same JSON-RPC, one request per POST, one JSON response, at
`http://127.0.0.1:8777/mcp`. Use this to run the server independently of the
client, as a LaunchAgent in your GUI session:

```bash
./scripts/build.sh --service
```

That installs to `~/Applications/desktop-mcp`, writes
`~/Library/LaunchAgents/com.sje397.desktop-mcp.plist`, and starts it. Logs go to
`~/Library/Logs/desktop-mcp.log`. Re-run the same command to update; it boots
the old job out first, so launchd picks up the new definition.

`APP_ID` and `AGENT_LABEL` are environment overrides if you want your own
namespace. Change `APP_ID` *before* you grant anything: it is half of what the
grant is recorded against.

## Safety

This gives whatever is on the other end of the connection full control of the
mouse, keyboard and screen. There is no confirmation step and no sandbox: a
`type_text` call types into whatever has focus, including a terminal.

- Don't expose the HTTP transport beyond loopback. It has no authentication.
- Treat the MCP client's own trust boundary as this server's trust boundary.
- Closing the lid and walking away does not stop it.

## Development

```bash
cargo build                 # debug
cargo test
./scripts/build.sh          # signed release, in place
./scripts/build.sh --no-sign
```

`./scripts/setup-signing.sh --show` prints which identity and keychain are in use
and what the keychain reports.

## License

MIT. See [LICENSE](LICENSE).

## Credits

Built on [rdev](https://github.com/Narsil/rdev) (input simulation),
[screenshots](https://github.com/nicholaslee119/screenshots-rs) (capture) and
[image](https://github.com/image-rs/image) (scaling and JPEG encoding).
