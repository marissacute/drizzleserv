# Installing drizzleserv on Ubuntu

This guide installs drizzleserv as an unprivileged systemd service on Ubuntu 24.04 or 26.04 (x86_64). The service serves Markdown and static files from `/var/www/md` on port 80.

This page is the manual, step-by-step path. For the scripted install via `deploy/install.sh`, see [README.md](README.md).

Run the commands from the project folder (the one containing `Cargo.toml`).

## Requirements

- Ubuntu 24.04 or 26.04, x86_64.
- Rust 1.89 or newer.
- A user account with `sudo`.

## 1. Install the build tools and Rust

Skip this step if `rustc --version` already shows 1.89 or newer.

```bash
sudo apt update
sudo apt install -y build-essential curl git
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
rustc --version    # must be 1.89 or newer
```

## 2. Get the source and build

```bash
git clone <repo-url> drizzleserv
cd drizzleserv
cargo build --release
```

Replace `<repo-url>` with this repository's URL. If the folder is already on the server, just `cd` into it. Build on the server, or on the same Ubuntu release and CPU type.

The binary ends up at `target/release/drizzleserv`.

## 3. Install the binary, service user and folders

```bash
sudo install -m 755 target/release/drizzleserv /usr/local/bin/drizzleserv
sudo useradd --system --user-group --no-create-home --shell /usr/sbin/nologin drizzleserv
sudo install -d -m 755 /etc/drizzleserv /var/www/md
```

The `drizzleserv` user needs only read access to the content. Do not make it the owner.

Add a start page:

```bash
echo '# Hello from drizzleserv' | sudo tee /var/www/md/index.md
```

## 4. Create the config

Copy the example without overwriting a config that already exists:

```bash
sudo cp -n deploy/config.example.yaml /etc/drizzleserv/config.yaml
```

The defaults listen on `0.0.0.0:80` and serve `/var/www/md`. The example leaves `server.domains` empty, which accepts any `Host` header. Add your domain names to reject other hosts with 421, for example:

```yaml
server:
  domains: [example.com, www.example.com]
```

`markdown.template` can point to an HTML file with `{{title}}` and `{{content}}` once each, in that order. `null` uses the built-in page. The template file is re-read when it changes; an invalid edit keeps serving the previous version. Changing the path in the config needs a restart.

HTTPS is opt-in. Add `server.domains` and a `server.tls` block. With `cert` and `key`, your own PEM files are used; without them, the server obtains and renews Let's Encrypt certificates. The ACME cache lives under the unit's `StateDirectory` (`/var/lib/drizzleserv/acme`). Keep certificates, keys and the cache outside `content.root`, and restart after a manual certificate renewal. The full TLS config and the staging option are in [README.md](README.md). Staging certificates are not trusted by browsers; use `staging: true` only for a test run.

Edit the file if needed:

```bash
sudoedit /etc/drizzleserv/config.yaml
```

Unknown keys stop startup. After upgrading from an older build, compare your config with the example; new keys such as `content.index`, `content.case_insensitive` and `markdown.max_file_mb` may be required.

Check the config before starting:

```bash
sudo -u drizzleserv /usr/local/bin/drizzleserv --config /etc/drizzleserv/config.yaml --check
```

Expected output: `config OK: /etc/drizzleserv/config.yaml`.

## 5. Install and start the service

```bash
sudo cp deploy/drizzleserv.service /etc/systemd/system/drizzleserv.service
sudo systemctl daemon-reload
sudo systemctl enable --now drizzleserv
```

Check that it runs:

```bash
systemctl status drizzleserv --no-pager
curl -i http://127.0.0.1/
journalctl -u drizzleserv -n 20 --no-pager
```

You should see the start page, an `active (running)` service running as `drizzleserv`.

## 6. Run the acceptance checks

Runs as the service user, not root:

```bash
systemctl show -p User --value drizzleserv    # drizzleserv
```

Restarts after being killed:

```bash
sudo systemctl kill -s SIGKILL drizzleserv
sleep 3
systemctl is-active drizzleserv                # active
```

Starts again after a reboot:

```bash
sudo reboot
# after the machine is back:
systemctl is-active drizzleserv                # active
```

Logs go to the journal:

```bash
journalctl -u drizzleserv
```

## Update

```bash
cd drizzleserv
git pull
cargo build --release
sudo install -m 755 target/release/drizzleserv /usr/local/bin/drizzleserv
sudo systemctl restart drizzleserv
```

Content and template edits need no restart. Config changes do.

## Uninstall

```bash
sudo systemctl disable --now drizzleserv
sudo rm /etc/systemd/system/drizzleserv.service
sudo systemctl daemon-reload
sudo rm /usr/local/bin/drizzleserv
```

Optional cleanup. The second command permanently deletes your content:

```bash
sudo rm -rf /etc/drizzleserv
sudo rm -rf /var/www/md
sudo userdel drizzleserv
```

## Firewall

```bash
sudo ufw allow 80/tcp
sudo ufw allow 443/tcp
```

Allow SSH before enabling `ufw`. A cloud provider may have its own firewall too.

## Before going public

- HTTPS is opt-in with `server.tls`; see [README.md](README.md). Without it the site is plain HTTP.
- Raw HTML in Markdown runs unfiltered. Only the server admin should be able to write to the content folder, and do not keep secrets there.
- `ProtectHome=true` hides `/home` from the service. Keep the content in `/var/www/md`.

## Troubleshooting

- **Startup fails:** run the `--check` command above. The error names the bad key, file or content root.
- **Port 80 is busy:** `sudo ss -ltnp | grep ':80'` shows which program holds it.
- **No logs:** `journalctl -u drizzleserv -f`.
- **404 for a file:** check `content.root`, the file name's case (`content.case_insensitive` controls matching), and that the service user can read it.
