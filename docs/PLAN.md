# drizzleserv: Plan and Tickets

Nov 28, 2026 · @Marissa

## Scope and open questions

Build one Rust binary (working name `drizzleserv`) with axum, pulldown-cmark and serde-saphyr, run it under systemd, and deliver it in 15 small tickets. HTTPS (T16) comes later.

Your answers are marked Confirmed. Please correct any assumption that is wrong.

| Question | Decision or assumption | Status |
| --- | --- | --- |
| Does it need HTTPS itself, with no proxy or CDN in front? | Plain HTTP first; built-in TLS (T16) comes later | Confirmed |
| How large are Markdown files? | Target about 1 MB. The default limit of 8 MB is my suggested headroom | Target confirmed |
| Are URLs always `/folder/file.md`, or also `/folder/file`? | `.md` stays in the URL, as in your example | Confirmed |
| Is everyone who can write to the content folder trusted? | Yes. Only the server admin adds files. Raw HTML and JavaScript run unfiltered | Confirmed |
| Which Markdown features beyond standard CommonMark? | Tables and GitHub-style heading anchors are required. Strikethrough, task lists and footnotes are small extras. Front matter is left for later | Based on your example |
| One site, or different folders per domain? | One folder; several domain names may point to it | Assumed |
| Do you need a theme, navigation or code highlighting? | One HTML template and a CSS file; highlighting can run in the browser | Assumed |
| Which Ubuntu version and CPU? | Ubuntu 24.04 or 26.04, x86\_64 | Assumed |

**Not in version 1:** directory listings, search, an admin UI, uploads or any server-side scripting.

## What your example file shows

In a test on your files, pulldown-cmark with a short heading-ID function rendered [POKEDEX.md](https://github.com/marissacute/poke-sparkle-pink/blob/master/POKEDEX.md) in 7.4 ms and broke no anchor links.

The file is 469 KB and 8,931 lines, with 601 tables and 609 headings. It also uses bold text, code spans, links, horizontal rules, line breaks made with two trailing spaces and one inline `<sub>` tag. I found no images, code fences, task lists, footnotes or front matter.

- **Tables are essential.** Without the table extension, pulldown-cmark renders none of them.
- **Anchors must work like GitHub's.** The file has 408 in-page links to 202 targets and no explicit IDs.
- **Compression matters.** The HTML is 1.46 MB, but 64 KB with gzip level 6. Gzip took about 4.6 ms in a separate Python test, so compress once and cache the result.
- **The CSS matters.** Wide tables need sideways scrolling on phones. The stat bars need a monospace font with block characters.

| Render time, median of 51 runs | pulldown-cmark 0.13 + heading IDs | comrak 1.2 |
| --- | --- | --- |
| POKEDEX.md (469 KB) | 7.4 ms | 22.0 ms |
| POKEDEX.md repeated 3 times (1.4 MB) | 23.8 ms | 82.7 ms |

Test setup: release build, Rust 1.97.0, 2-CPU cloud sandbox (Intel Xeon, 2.1 GHz). It times rendering only, not disk or network, so expect different numbers on your server.

I also checked anchor links in POKEDEX.md, MOVES.md and TRAINERS.md that point to those files or TYPE\_CHART.md. All 17,145 in the pulldown-cmark output resolved, and comrak had no broken ones either.

**About 1 MB and GitHub:** [GitHub's docs](https://docs.github.com/en/repositories/working-with-files/managing-large-files/about-large-files-on-github) block files over 100 MiB and warn above 50 MiB. The limit you've seen may be about displaying a file, which that page doesn't cover. About 1 MB remains the design target.

## Rust libraries

Use pulldown-cmark for Markdown. It is a [pull parser that builds no document tree](https://docs.rs/crate/pulldown-cmark/latest), designed for speed with few allocations. That suits large files.

| Markdown option | Version | Fit for your needs | Catch |
| --- | --- | --- | --- |
| [pulldown-cmark](https://docs.rs/crate/pulldown-cmark/latest) (recommended) | 0.13.6, Oct 30, 2026; Rust 1.71.1+ | CommonMark; optional tables, task lists, footnotes, strikethrough; optional x64 SIMD | You add heading anchors and similar extras yourself |
| [comrak](https://docs.rs/crate/comrak/latest) (alternative) | 1.2.0, Nov 23, 2026; Rust 1.89+ | Fuller GitHub-style features, including autolinks and header IDs | Builds a syntax tree and says it is not the fastest. Raw HTML needs the `unsafe` option. 1.0 came out on Nov 17 |

In the test above, comrak's built-in heading IDs broke no links, but it took about 3 to 3.5 times as long. Choose it if you'd rather not maintain heading-ID code.

**No streaming needed:** pulldown-cmark takes the whole file as one string. At about 1 MB, version 1 can render each page in memory.

| Job | Crate | Notes |
| --- | --- | --- |
| Async runtime | `tokio` 1 | Also handles signals and blocking tasks |
| HTTP server | `axum` 0.8 | [0.8.9 is the current release](https://axumrust.com/); 0.9 will bring breaking changes |
| Raw files | `tower-http` 0.7, `fs` feature | [0.7 added strong ETags to `ServeDir`](https://github.com/tower-rs/tower-http/releases); 0.7.1 is current |
| YAML | `serde` 1 and `serde-saphyr` 2 | [Typed parsing](https://docs.rs/serde-saphyr/latest/serde_saphyr/); 2.2.0 needs Rust 1.89+ |
| URL decoding | `percent-encoding` | Decode the path exactly once |
| Logging | `tracing`, `tracing-subscriber` | Output goes to the systemd journal |
| Errors | `anyhow` | Clear startup errors |
| Cached gzip (T13) | `flate2` | Compresses each cached page once |
| Cache (T13) | `moka` | Size-limited in-memory cache |
| Tests | `tempfile`, `tower`, `http-body-util` | Test the router without opening a port |

**Avoid `serde_yaml`:** it is deprecated. Its forks `serde_norway` and `serde_yaml_ng` [had no releases after 2024 in a recent project review](https://github.com/dortort/dgossgen/pull/60).

Starting `Cargo.toml` entries (add each crate in the ticket that first needs it):

```toml
[dependencies]
tokio = { version = "1", features = ["rt-multi-thread", "macros", "net", "signal", "fs", "sync", "time"] }
axum = "0.8"
tower-http = { version = "0.7", features = ["fs", "trace", "catch-panic", "compression-gzip"] }
pulldown-cmark = { version = "0.13", default-features = false, features = ["html"] }
serde = { version = "1", features = ["derive"] }
serde-saphyr = { version = "2", default-features = false, features = ["deserialize"] }
percent-encoding = "2"
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter"] }
anyhow = "1"
```

## Architecture and config

Each request passes two checks before the server touches file content.

A folder URL serves `index.md`, then `index.html`. A folder URL without a trailing slash redirects, so relative links keep working.

| URL | File under the root `/var/www/md` | Result |
| --- | --- | --- |
| `/folder/file.md` | `folder/file.md` | Rendered HTML |
| `/folder/` | `folder/index.md` or `folder/index.html` | Rendered or raw |
| `/folder` | `folder/` | 308 redirect to `/folder/` |
| `/js/app.js` | `js/app.js` | Raw, with its content type |
| `/page.html` | `page.html` | Raw |
| `/.env` or `/../etc/passwd` | none | 404 |

The finished `config.yaml` looks like this. Unknown keys should stop startup, so typos don't pass silently.

```yaml
server:
  bind: "0.0.0.0"        # IP address to listen on
  port: 80
  domains:               # accepted Host names; [] accepts any
    - example.com
    - www.example.com

content:
  root: /var/www/md
  index: [index.md, index.html]

markdown:
  template: null         # null = built-in HTML template
  max_file_mb: 8         # larger files get a 413 error
  max_concurrent_renders: 2

cache:
  enabled: true
  max_mb: 64             # counts plain and gzip copies
```

A domain does not decide where the server listens. DNS points the domain to your machine, the server listens on an IP and port, and it compares each request's `Host` header with `domains`.

Suggested source layout: `main.rs` (startup), `config.rs`, `router.rs` (host check and dispatch), `resolve.rs` (URL to file), `markdown.rs`, `template.rs` and `cache.rs`.

## Tickets for the Cursor agent

Give the agent one ticket at a time, in order, and commit after each one passes. T01–T02 give you a running service, T03–T06 files and folders, T07–T11 Markdown, and T12–T15 performance and release.

First export this doc as Markdown to docs/PLAN.md in your repository, so the agent can read the URL table, config and service file. Then save these project rules as `AGENTS.md` in the repository root:

```markdown
# drizzleserv: project rules
- A small, fast Markdown and static file server in Rust. Single binary, Linux.
- Priorities: correctness and path safety, then simplicity, then speed.
- Implement only the current ticket. Do not start later tickets.
- Add a crate only when the ticket needs it. Check its current docs on docs.rs; do not rely on memory for APIs.
- No unwrap() or expect() on request paths. Errors become HTTP responses and log lines.
- Never block the async runtime: Markdown rendering runs in spawn_blocking.
- Keep main.rs small. Keep the router testable without opening a port.
- Requires Rust 1.89 or newer. Commit Cargo.lock.
- The reference document is tests/fixtures/POKEDEX.md (added in T07). Target about 1 MB per Markdown file. No streaming.
- Done means: cargo fmt --check, cargo clippy --all-targets -- -D warnings and cargo test all pass.
```

Then use this prompt: *"Read AGENTS.md. Use docs/PLAN.md for reference. Implement the ticket below. First list the files you will change. Then write the code and a test for each acceptance criterion that can be automated. Finish by running fmt, clippy and tests, and list any checks I must do by hand."*

### T01 · Hello world server — Done

**Build**

- Create the Cargo project `drizzleserv` with tokio, axum, tracing and anyhow.
- Listen on `127.0.0.1:8080`. `GET /` returns `Hello, world!`.
- Log startup and shut down cleanly on SIGINT and SIGTERM.

**Done when**

- `curl -i http://127.0.0.1:8080/` returns 200 and the greeting.
- Ctrl+C and `kill -TERM` both exit with code 0.
- A router test passes without opening a port.

### T02 · Run it as an Ubuntu service — Done

**Build**

- Add `deploy/drizzleserv.service` from the Ubuntu section below, without `--config` for now.
- Add a README with the build, install, update and uninstall commands.

**Done when**

- `systemctl status drizzleserv` shows it running as user `drizzleserv`, not root.
- It starts again after a reboot and after `sudo systemctl kill -s SIGKILL drizzleserv`.
- `journalctl -u drizzleserv` shows the logs.

### T03 · YAML configuration — Done

**Build**

- Load typed config with serde-saphyr from `--config <path>` (default `/etc/drizzleserv/config.yaml`).
- Support only `server.bind`, `server.port` and `content.root` for now. Later tickets add their own keys.
- Use `deny_unknown_fields`. Check at startup that the root exists and is a directory.
- Add `--check` to validate the config and exit. Add `--config` to the service file.

**Done when**

- Changing the port and restarting takes effect.
- A typo, bad value or missing root gives a clear message and a non-zero exit.

### T04 · Domain check — Done

**Build**

- Add `server.domains`. Compare it with the `Host` header, ignoring letter case, the port and a trailing dot. Handle bracketed IPv6 addresses.
- Return 421 for other hosts and 400 for a missing or malformed host. An empty list accepts any host.

**Done when**

- `curl -H 'Host: example.com'` returns 200 for a listed domain.
- `curl -H 'Host: evil.test'` returns 421. Tests cover each matching rule.

### T05 · Serve raw files safely — Done

**Build**

- In `resolve.rs`, percent-decode the URL path once and map it under `content.root`.
- Reject `..` segments, backslashes, NUL bytes, invalid UTF-8 and any segment starting with a dot.
- Canonicalize the root and target. Reject a target outside the root, including through a symlink.
- Pass the resolved file to tower-http `ServeFile`. Do not read whole files into memory. `.md` files stay raw until T07.
- Allow only GET and HEAD; others get 405. Remove the hello-world route.

**Done when**

- HTML, JS, CSS, PNG and an unknown binary type arrive byte for byte, with sensible content types.
- HEAD, Range and `If-Modified-Since` requests work.
- `/../`, `/%2e%2e/`, `/%252e%252e/`, `/.env` and an escaping symlink all return 404. Test with `curl --path-as-is`.

### T06 · Folder structure — Done

**Build**

- Serve nested folders and file names with spaces or non-ASCII characters.
- Add `content.index`. Try each name in order for a folder URL.
- Redirect `/folder` to `/folder/` with 308 and keep the query string. The redirect must never point to another host, including for paths starting with `//`.
- Add a plain 404 page. Never list directory contents or reveal server paths.

**Done when**

- Every row of the URL table above has a passing test.
- A folder without an index file returns 404.

### T07 · Markdown, first version — Done

**Build**

- For `.md` files (any letter case), render CommonMark with pulldown-cmark and no extensions.
- Wrap the output in a minimal HTML5 page with UTF-8 and viewport meta tags. Use the escaped file name as the title.
- Send `text/html; charset=utf-8`. Render in `spawn_blocking`.
- Add `markdown.max_file_mb` (default 8); return 413 above it. Copy POKEDEX.md, MOVES.md and TRAINERS.md from your example repository into tests/fixtures/. Invalid UTF-8 returns 500 and a log line.

**Done when**

- `/folder/file.md` shows headings, lists, links, images and code blocks.
- Editing a file shows up on refresh without a restart.
- Other file types behave as before.

### T08 · Inline HTML and JavaScript — Done

**Build**

- Keep pulldown-cmark's raw HTML events unchanged. No sanitizer, escaping filter or regex rewriting.
- Add fixture files with exact expected output.

**Done when** tests prove that:

- A `<script>` block with blank lines, `*`, `_`, `<` and `&&` stays unchanged.
- `<style>`, comments, inline `<span>` and attributes such as `onclick` survive.
- Markdown inside a `<div>` is parsed after a blank line, and stays raw without one.
- HTML in backticks or fenced code is escaped and does not run.
- A button with a script works in a real browser (manual check).

### T09 · Tables and other extensions — Done

**Build**

- Enable tables first. The reference file depends on them.
- Then add strikethrough, task lists and footnotes, one commit each.
- Use the first H1 within the first 100 parser events as the page title. Otherwise use the file name.

**Done when**

- POKEDEX.md renders 601 tables. A `---` line directly after a table becomes a horizontal rule.
- Two trailing spaces make a line break, and the Markdown link inside `<sub>` works.
- Each extension has a fixture test, and all T08 tests still pass.
- A title containing `<script>` is escaped in `<title>`.

### T10 · GitHub-style heading anchors — Done

**Build**

- Make each ID from the heading text, including code spans. Trim and lowercase it, keep letters, digits, `-` and `_`, turn each space into `-`, and drop everything else.
- Add `-1`, `-2` and so on for duplicates. Track used IDs so a suffix never collides with another heading.
- Transform the event stream, buffering one heading at a time. This is a close match for GitHub's behavior, not a full copy of it.

**Done when**

- `#1 Igglybuff` becomes `1-igglybuff`, `#34 Nidoran♀` becomes `34-nidoran`, and `#144 Mime Jr.` becomes `144-mime-jr`.
- A test renders the three fixtures and finds no broken anchor links among them, including links such as `MOVES.md#pound`.
- Tests cover duplicates, suffix collisions, inline code, non-ASCII text and empty headings. Non-empty IDs are unique.

### T11 · HTML template and CSS — Done

**Build**

- Add `markdown.template`: an HTML file containing `{{title}}` and `{{content}}` once each, in that order.
- Load and check it at startup, then split it into three parts. Use no template engine.
- Ship a small readable default. Custom CSS is an ordinary file under the content root.
- In the default CSS, give tables borders and let wide tables scroll sideways on phones. Use a monospace font that shows the block characters in the stat bars.

**Done when**

- A custom template applies after a restart.
- Missing or repeated placeholders stop startup. Placeholder text inside Markdown is left alone.
- POKEDEX.md is readable on a phone and a desktop, and its stat bars line up (manual check).

### T12 · 1 MB pages — Done

**Build**

- Render each page fully in memory. Do not add streaming.
- Reserve the HTML output buffer up front, about 3.2 times the source size.
- Add `markdown.max_concurrent_renders` (default 2). Acquire a permit before reading the file, and keep it inside the `spawn_blocking` task until rendering ends.
- Add a repeatable benchmark for POKEDEX.md and for a copy repeated three times (1.4 MB).

**Done when**

- Both test files render completely. A file over the limit returns 413.
- Render time and peak memory on your server are recorded. Compare them with the test results above.
- A static file still loads quickly while 50 requests for the 1.4 MB page are running.

### T13 · Caching with compressed pages — Done

**Build**

- Add the `cache` settings. Use moka (`future` feature), limited by total bytes. Each entry holds the plain HTML and a gzip copy (`flate2`, level 6). Count both, and compress once inside `spawn_blocking`.
- Send the gzip copy when `Accept-Encoding` allows it, including correct handling of `q=0`. Send `Vary: Accept-Encoding` and `Cache-Control: no-cache`.
- Build ETags from file size, modification time, template hash, renderer version and encoding. A matching `If-None-Match` gets a 304 without reading or rendering. HEAD does not render either.
- Include size and modification time in the cache key. Concurrent misses render once. Resolve the path on every request.

**Done when**

- A repeat request returns 304. Editing the file, or the template followed by a restart, changes the ETag.
- Tests prove one render for 100 concurrent misses. Deleted files return 404 at once.
- The gzip response for POKEDEX.md is under 100 KB.

### T14 · Compression and speed — Done

**Build**

- Add gzip for static text files with tower-http `CompressionLayer`. Check that it leaves already encoded Markdown responses alone and that Range requests still behave.
- Add a release profile with `lto = true` and `codegen-units = 1`. Keep the default panic unwinding, so one panic need not stop the server.
- Benchmark with `oha`: cached POKEDEX.md, uncached POKEDEX.md, a static file and the 1.4 MB copy. Try pulldown-cmark's `simd` feature and keep it only if it helps.

**Done when**

- `BENCHMARKS.md` records hardware, commands, requests per second, p50 and p99 latency, and memory.
- Proposed first target on your server: p99 under 10 ms for the cached, gzipped POKEDEX.md, tested locally with 50 connections. This is a goal, not a measured result.

### T15 · Hardening and release — Done

**Build**

- Add panic catching, request logs (method, path, status, duration) and `X-Content-Type-Options: nosniff`.
- Limit how long a client may take to send headers and how many connections can be open. This may need a lower-level hyper setup or `axum-server`; check current docs.
- Add `deploy/install.sh`, a sample config and a full README. The script must not overwrite an existing config.
- Run `cargo audit`.

**Done when**

- A fresh Ubuntu VM works by following only the README.
- Stalled connections are closed, and `systemctl stop` finishes within 10 seconds during a large download.

### T16 · Later: built-in HTTPS — Done

**Build**

- First compare `axum-server` with rustls and your own certificate files against automatic Let's Encrypt certificates (for example `rustls-acme`). Propose one before coding.
- Add TLS settings, port 443 and an HTTP-to-HTTPS redirect to configured domains only. Check hosts for HTTP/2 too.
- Keep certificate state in a systemd `StateDirectory`. If using HTTP validation, allow only the needed `/.well-known/acme-challenge/` path.

**Done when**

- HTTPS works with a trusted certificate, renewal is tested against a staging service, and private keys are outside the content root.

## Ubuntu service setup

Run `drizzleserv` as its own unprivileged user under systemd, with only the extra right to use ports below 1024. These commands have not been run against your server, so verify them during T02.

1. Install the build tools and Rust through [rustup](https://rustup.rs). You need Rust 1.89 or newer. [Ubuntu 26.04's default is 1.93.1](https://discourse.ubuntu.com/t/rust-on-ubuntu-april-2026/79651); rustup works on either release.

```bash
sudo apt update
sudo apt install -y build-essential curl git
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

2. In the project folder, build and install. Build on the server, or on the same Ubuntu release and CPU type.

```bash
cargo build --release
sudo install -m 755 target/release/drizzleserv /usr/local/bin/drizzleserv
```

3. Create the service user and folders.

```bash
sudo useradd --system --user-group --no-create-home --shell /usr/sbin/nologin drizzleserv
sudo install -d -m 755 /etc/drizzleserv /var/www/md
echo '# Hello from drizzleserv' | sudo tee /var/www/md/index.md
```

The `drizzleserv` user only needs read access to the content. Don't make it the owner.

4. From T03 on, create the config. Start with only the keys the program supports so far, because unknown keys are rejected.

```bash
sudo tee /etc/drizzleserv/config.yaml >/dev/null <<'EOF'
server:
  bind: "0.0.0.0"
  port: 80
content:
  root: /var/www/md
EOF
```

5. Save this as `deploy/drizzleserv.service`. For T02, remove `--config` and the path after it; the server is then on port 8080, local only.

```ini
[Unit]
Description=drizzleserv Markdown web server
Wants=network-online.target
After=network-online.target

[Service]
Type=simple
User=drizzleserv
Group=drizzleserv
ExecStart=/usr/local/bin/drizzleserv --config /etc/drizzleserv/config.yaml
Restart=on-failure
RestartSec=2
TimeoutStopSec=10
Environment=RUST_LOG=info
LimitNOFILE=65536

# Allow ports 80 and 443 without root
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE

# Sandbox
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
PrivateDevices=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
RestrictSUIDSGID=true
LockPersonality=true
MemoryDenyWriteExecute=true

[Install]
WantedBy=multi-user.target
```

`ProtectHome=true` hides `/home` from the service, so keep the content in `/var/www/md`.

6. Enable the service and check it.

```bash
sudo cp deploy/drizzleserv.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now drizzleserv
systemctl status drizzleserv
journalctl -u drizzleserv -f
```

Test with `curl -i http://127.0.0.1:8080/` at T02, or port 80 after T03. After T04, add `-H 'Host: example.com'`.

7. When you go public, point your domain's DNS to the server and open the port. If the port is busy, `sudo ss -ltnp` shows which program holds it.

```bash
sudo ufw allow 80/tcp
```

If `ufw` is not active yet, allow SSH before enabling it. A cloud provider may have its own firewall too.

**Updates:** rebuild, repeat the `install` command in step 2, then run `sudo systemctl restart drizzleserv`. Content edits need no restart. Config and template changes do.

**Before going public:** raw HTML means anyone who can write to `/var/www/md` can run JavaScript on your site. Give write access only to the server admin. Don't keep secrets there, and note that version 1 uses unencrypted HTTP.
