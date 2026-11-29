# drizzleserv

A small, fast Markdown and static file server in Rust. One binary, Linux, systemd.

It serves files from a content folder and renders `.md` files to HTML. It also supports folder indexes, safe paths, a Host allowlist, optional case-insensitive lookup, GitHub-style heading anchors, Markdown extensions, and a built-in or custom HTML template.

## Requirements

- Ubuntu 24.04 or 26.04, x86_64.
- Rust 1.89 or newer.
- A user account with `sudo`.

## Install

From a fresh Ubuntu server:

```bash
# 1. Build tools and Rust
sudo apt update
sudo apt install -y build-essential curl git
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
rustc --version    # must be 1.89 or newer

# 2. Get the source and build it
git clone <repo-url> drizzleserv
cd drizzleserv
cargo build --release

# 3. Install and start the service
sudo ./deploy/install.sh
```

Replace `<repo-url>` with this repository's URL. If the project folder is already on the server, skip the clone and `cd` into it.

`deploy/install.sh` installs the binary, creates the `drizzleserv` user and `/var/www/md`, installs the sample config **without overwriting an existing one**, installs the systemd unit, checks the config, and starts the service.

Check it:

```bash
systemctl status drizzleserv
curl -i http://127.0.0.1/
journalctl -u drizzleserv -f
```

The default config listens on `0.0.0.0:80`, serves `/var/www/md`, and uses `index.md`, `index.html` then `index.htm` for folder URLs. Edit `/etc/drizzleserv/config.yaml` after installing; config changes need a restart.

## Configuration

The full sample is [deploy/config.example.yaml](deploy/config.example.yaml). The supported keys are:

```yaml
server:
  bind: "0.0.0.0"          # address to listen on
  port: 80
  domains: []              # accepted Host names; required for TLS; [] accepts any
  tls:                     # omit to serve plain HTTP only
    port: 443
    # With cert and key, your own PEM files are used. Without them, the
    # server obtains and renews Let's Encrypt certificates.
    cert: /etc/drizzleserv/fullchain.pem
    key: /etc/drizzleserv/privkey.pem
    email: admin@example.com          # optional ACME contact
    staging: false                    # true = Let's Encrypt staging (not browser-trusted)
    cache: /var/lib/drizzleserv/acme  # optional; default shown
content:
  root: /var/www/md
  index: [index.md, index.html, index.htm]
  case_insensitive: false  # match file names ignoring ASCII case
markdown:
  template: null           # path to a custom HTML template; null = built-in
  max_file_mb: 8
  max_concurrent_renders: 2  # render at most this many Markdown pages at once
cache:
  enabled: true            # keep rendered pages in memory
  max_mb: 64               # counts the plain and gzip copies
```

TLS is off when `tls` is absent. When enabled, port 80 redirects to HTTPS for the configured `domains`. With `cert` and `key`, those PEM files are used. Without them, the server obtains and renews Let's Encrypt certificates with TLS-ALPN-01, keeping state in `/var/lib/drizzleserv` (the unit's `StateDirectory`). `staging: true` uses the Let's Encrypt staging service; staging certificates are not trusted by browsers, so use it only for test runs. Certificates, keys and the ACME cache must stay outside `content.root`, and the `drizzleserv` user must be able to read manual certificate and key files. After a manual certificate renewal, restart the service.

The cache keeps each rendered Markdown page as plain HTML and as gzip, within `cache.max_mb`. Repeat requests revalidate with an ETag and get a 304; edits to the file or the template invalidate the entry. Static text files are gzipped on the fly when the client accepts it, and Range requests are left uncompressed.

Unknown keys stop startup. Validate before restarting:

```bash
sudo -u drizzleserv /usr/local/bin/drizzleserv --config /etc/drizzleserv/config.yaml --check
```

`markdown.template` must contain `{{title}}` and `{{content}}` exactly once, in that order. The template file is re-read when it changes, so edits apply on the next request; an invalid edit keeps serving the previous version and logs the error. A custom template can link a stylesheet served from the content root.

## Service management

```bash
sudo systemctl restart drizzleserv
systemctl status drizzleserv
sudo journalctl -u drizzleserv -n 50 --no-pager
```

Content and template edits take effect on the next request. Config edits need a restart.

The server closes connections that do not send request headers within 10 seconds, keeps at most 1024 connections open per listener, and gives in-flight responses 5 seconds to finish on shutdown. Markdown rendering is limited to `markdown.max_concurrent_renders` (default 2) at once, so a few large pages cannot exhaust memory; static files are not affected. Each request logs its client IP, method, path, status and duration to the journal.

## Update

```bash
cd drizzleserv
git pull
cargo build --release
sudo ./deploy/install.sh
```

The script keeps the existing config and restarts the service.

## Uninstall

```bash
sudo systemctl disable --now drizzleserv
sudo rm /etc/systemd/system/drizzleserv.service
sudo systemctl daemon-reload
sudo rm /usr/local/bin/drizzleserv
```

Optional, and permanent:

```bash
sudo rm -rf /etc/drizzleserv /var/www/md
sudo userdel drizzleserv
```

## Manual install

For the step-by-step manual path, firewall notes and troubleshooting, see [INSTALL.md](INSTALL.md).

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Test fixtures live in [tests/fixtures](tests/fixtures); a small example page is [examples/pokedex.md](examples/pokedex.md).

Render benchmark (POKEDEX.md and a three-times repeated 1.4 MB copy):

```bash
cargo test --release -- --ignored --nocapture benchmark_pokedex_render
```

Full server benchmark results with `oha` are in [BENCHMARKS.md](BENCHMARKS.md).

## Firewall

```bash
sudo ufw allow 80/tcp
sudo ufw allow 443/tcp
```

Allow SSH before enabling `ufw`. A cloud provider may have its own firewall too.

## Before going public

- HTTPS is opt-in with `server.tls`. Without it the site is plain HTTP.
- Raw HTML in Markdown runs unfiltered. Only the server admin should be able to write to the content folder, and do not keep secrets there.
- The `drizzleserv` user needs only read access to the content; do not make it the owner.
