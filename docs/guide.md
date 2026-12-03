# forgenerd guide

Everything you need to install, run and maintain forgenerd.

## Requirements

- Linux (x86_64 or arm64) with systemd
- Docker Engine with the Compose plugin (and buildx for git builds)
- Ports 80 and 443 free for Caddy

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/forgenerd/forgenerd/main/scripts/install.sh | sudo bash
```

The installer creates a `forgenerd` system user, puts the binary in `/usr/local/bin`,
keeps data in `/var/lib/forgenerd` and starts the `forgenerd` systemd service. On small
machines it also adds a swapfile (skip with `--no-swap`). Run it with `--help` for every
option. New installs expose the panel on port 4367 so you can open it without an SSH
tunnel; use `--private-panel` if you want the panel reachable only through localhost.
Upgrades preserve the current panel exposure. Use `--dry-run` to preview the planned
changes without requiring Docker or modifying the host.

When it finishes it prints a one-time setup token. You can also find it with
`journalctl -u forgenerd`.

### Open the panel

By default, the panel listens on `0.0.0.0:4367`. Open it at
`http://<server-ip>:4367` after allowing inbound TCP 4367 in your cloud provider's
firewall. This is plain HTTP; once the panel domain serves HTTPS, rerun the installer
with `--private-panel` and close the public port.

For a private install, pass `--private-panel` to the installer. The panel then listens
on `127.0.0.1:4367`; open an SSH tunnel from your machine:

```sh
ssh -L 4367:127.0.0.1:4367 you@your-server
```

Then browse to <http://localhost:4367>, enter the setup token and create the admin
account.

### Use your own domain

1. Point a wildcard DNS record at the server: `*.example.com` as an A (and AAAA) record.
2. In **Settings**, set the root domain to `example.com`.

The panel is then served at `https://hero.example.com`, and each exposed app at
`https://<app>.example.com`. Certificates are issued automatically. Apps can also have
custom domains, set on their **Domains** tab.

A custom domain can redirect instead of serving the app: set `www.example.com` to
**Redirect to example.com** and visitors get a permanent (301) redirect that keeps the
path and query. A domain can only redirect to the app's default domain or to another of
its domains that serves the app.

To keep an app private without taking it offline, set a username and password under
**Password protection** on the same tab. The proxy then asks for them on every domain of
the app. The password is stored only as a bcrypt hash and is never shown again.

## Deploy an app

1. Create a project, then an app inside it.
2. Choose how it is deployed: an image, a git repository (public, or private with an
   access token or deploy key), or a Compose file.
3. Set the port the app listens on and, if needed, a health check path, environment
   variables, volumes and resource limits on the **Config** tab.
4. Click **Deploy**. The build log streams live.

To bring over an existing `.env` file, click **Paste .env** above the environment
variables and paste its contents. Comments, `export` and quoted values (including
multi-line ones in double quotes) are understood, and variables that already exist are
replaced. Nothing is saved until you click **Save changes**.

For a monorepo, set **Build directory** on a git app's **Deployments** tab, for example
`apps/api`. The image is built from that directory (its `Dockerfile`, or Railpack's
detection) instead of the repository root, so it can't use files outside it. Pushes to
the branch still deploy every app that builds from that repository.

Some values are needed while a git app is built rather than when it runs, such as
`NEXT_PUBLIC_*` for Next.js or `VITE_*` for Vite. Tick **Build** next to those variables
on the **Config** tab. With a Dockerfile they are passed as build arguments (declare them
with `ARG NAME`); with Railpack they are available to every build step. They stay in the
app's runtime environment too. Docker build arguments can be read back from the image
with `docker history`, so the panel asks before passing a secret that way; Railpack
passes them as BuildKit secrets, which aren't stored in the image. Names that would
change the build tools themselves (`PATH`, `HOME`, proxies, and `DOCKER_*`, `BUILDKIT_*`,
`RAILPACK_*` and similar) can't be passed.

For push-to-deploy, copy the webhook URL and secret from the app's **Deployments** tab
into your git host. Pushes to the configured branch trigger a deploy.

To deploy from CI, for example after a workflow pushes a new image, use the app's deploy
hook (image, git and compose apps). The **Deployments** tab shows a command to copy:

```yaml
# GitHub Actions, after pushing the image. Store the app's secret as a repository
# secret named FORGENERD_DEPLOY_SECRET.
- run: curl -fsS -X POST -H "Authorization: Bearer $FORGENERD_DEPLOY_SECRET" https://panel.example.com/webhooks/deploy/<app-id>
  env:
    FORGENERD_DEPLOY_SECRET: ${{ secrets.FORGENERD_DEPLOY_SECRET }}
```

The secret can only deploy that app, so it is safer to hand to CI than an API token,
which can do anything in the panel. The panel must be reachable from CI, usually
through a panel domain. An app keeps its secret when its deployment method changes.
If the secret leaks, click **Rotate** next to it: the old secret stops working at once
for both the git webhook and the deploy hook, so update your git host and CI with the
new one. A deploy or
rollback that fails sends a `deploy.failed` notification naming the commit (or image)
and the error, and says whether the previous version is still serving.

To run database migrations or other one-time setup, set a **Release command** on the
**Config** tab (image and git apps), for example `npm run migrate`. Each new version
runs it once with `/bin/sh -c` in a throwaway container from its image, with the app's
environment, volumes and network, before it starts taking traffic. If the command fails
or runs longer than the health check timeout, the deploy fails and the current version
keeps serving. Rollbacks and self-healing restarts don't run it again. The image needs
`/bin/sh`, and its own entrypoint is skipped.

### Commands and scheduled jobs

To run a command once, for example `npm run migrate` or a seed script, enter it under
**Run a command** on the app's **Commands** tab (image and git apps, once deployed). It
runs in the background; its status, duration and last 100 lines of output appear below,
and the newest 50 commands are kept per app.

To run a command on a schedule, for example `npm run cleanup` every night, add it under
**Scheduled jobs** on the same tab. Commands and job runs work like a release command: a
throwaway container from the app's current image runs it with `/bin/sh -c`, with the
app's environment, volumes, network and resource limits. Schedules are 5-field cron in
UTC, and **Run now** starts a run immediately.

A job doesn't start while its previous run is still going, and a run stops after one
hour. Jobs don't run until the app is deployed, or while it's stopped. Each run keeps the
last 100 lines of output and the newest 50 runs are kept per job. Failed runs send a
`job.failed` notification.

Apps reach each other on the internal network by app name, for example
`postgres://main-db:5432`.

To rename an app, click the pencil next to its name. Its default domain moves to
`<new-name>.example.com` and a certificate is issued for it; the old domain stops
serving. Its internal address changes too, so update apps that connect to it by the old
name. Containers, volumes and backups keep their original names, so that name stays
reserved for this app.

### Preview environments

A git app can deploy a preview of each open pull request (merge request on GitLab):

1. On the app's **Previews** tab, tick **Enabled**. Previews are off until you do. An
   app that clones a private repository with a deploy key needs an access token instead
   (set on the **Deployments** tab), so the panel can ask the git host about its pull
   requests. A read-only token is enough; on GitHub, a fine-grained token with Contents
   and Pull requests set to read.
2. On your git host, add pull request events to the app's existing webhook: **Pull
   requests** on GitHub and Gitea, **Merge request events** on GitLab.
3. Set **Preview variables** on the same tab, for example a separate `DATABASE_URL`.
   Previews never get the app's own variables, so production secrets stay out of them.

Opening a pull request creates an app named `<app>-pr-<number>` that builds the pull
request's branch, served at `<app>-pr-<number>.example.com` when a root domain is set.
New commits redeploy it, and closing or merging the pull request deletes it with its
volumes. It copies the app's build settings, port, health check, limits, release command
and volume mount paths, but starts with empty volumes, no custom domains and no jobs.
It uses the app's password, if it has one.

Previews are only made for pull requests from the same repository, never from forks,
and an app runs at most 3 at a time: further pull requests get one when another closes.
Change the number (1 to 20) next to **Enabled**; each preview is a full build and
container on the server, so raise it with the app's size and memory limit in mind.
Previews keep the settings and variables they were created with: close and reopen the
pull request, or delete the preview, to pick up changes. Turning previews off keeps the
existing ones until their pull requests close, and deleting the app deletes its previews.

If a close event never arrives, for example because the panel was down, an hourly check
asks the git host's API about each preview's pull request and deletes previews of closed
ones. It uses the app's access token, or no token for a public repository. When the host
can't answer, previews that haven't been deployed for
14 days are deleted instead; the pull request's next commit creates a new one.

### Private images

To deploy images from a private registry, add a login under **Settings > Container
registries**: the registry host (for example `ghcr.io`, `registry.gitlab.com` or
`docker.io`), a username and an access token with read access. Each deploy uses the
login that matches its image's registry, whether it's an image app, a service in a
Compose stack or the base image of a Dockerfile build. Images without a registry host,
like `acme/api`, come from Docker Hub, so a `docker.io` login also lifts Docker Hub's
anonymous pull limit.

Logins are encrypted at rest and never shown again. To change one, remove it and add it
again. forgenerd never runs `docker login`: each build or Compose deploy gets a
temporary Docker config that is deleted when it finishes. Registries with short-lived
tokens, such as AWS ECR, are not supported yet.

## Backups

Add an S3 target on the **Backups** page, then create backup jobs:

- **Postgres** and **MySQL** jobs dump the database with `pg_dump` or `mysqldump` inside
  the database container.
- **Volume** jobs archive a named volume.

Jobs run on a cron schedule (UTC) and keep the newest N backups. Open a job's history and
click **Restore** to replace the current data with a backup. Volume restores stop the app
while they run.

### Backing up forgenerd itself

On the **Maintenance** page, choose an S3 target under **Panel backup**. This backs up the
panel's database: apps, domains, environment variables, jobs and settings. Secrets in it
are encrypted with the master key, which is never uploaded. **Copy
`/var/lib/forgenerd/master.key` somewhere safe.** Without it a panel backup cannot be
decrypted.

To rebuild a lost server:

```sh
# On the new server, after installing forgenerd:
sudo systemctl stop forgenerd
sudo install -o forgenerd -g forgenerd -m 600 master.key /var/lib/forgenerd/master.key
sudo -u forgenerd forgenerd restore-db /path/to/forgenerd.db.gz
sudo systemctl start forgenerd
```

Then redeploy each app, and restore its data from the app backups.

## Maintenance

The **Maintenance** page shows disk usage, removes old app images and build cache (on a
schedule or on demand, always keeping the newest few images per app for rollback), and
checks for new releases.

forgenerd checks free disk space every minute. When less than 10% (or 1 GB) is free, it
removes old app images first; if that is not enough, every panel page shows a warning and a
`system.disk_low` notification is sent once. The warning clears by itself when space is
freed.

Container logs are rotated: each app, Compose service (unless the stack sets its own
`logging`) and Caddy keeps at most 30 MB of logs (three 10 MB files). Apps pick this up on
their next deploy.

### Upgrade

Re-run the installer. The binary is replaced in place, database migrations run on
start, and your data and secrets are kept. Running apps and Caddy keep serving while
forgenerd restarts.

### Forgot your password

```sh
sudo -u forgenerd forgenerd reset-password you@example.com
```

It reads the new password from standard input and signs out every session.

## Configuration

| Variable | Default | Purpose |
| --- | --- | --- |
| `FORGENERD_DATA_DIR` | `/var/lib/forgenerd` | Database, master key, build and backup scratch space |
| `FORGENERD_LISTEN` | `127.0.0.1:4367` | Binary default. The installer uses `0.0.0.0:4367` for new installs unless `--private-panel` is passed |
| `FORGENERD_MASTER_KEY` | read from `master.key` | Base64 32-byte key that encrypts secrets |
| `FORGENERD_REPO` | `forgenerd/forgenerd` | GitHub `owner/name` that updates are installed from and checked against |
| `FORGENERD_BLUEPRINTS_URL` | the official catalog | URL of the blueprint catalog (`catalog.json` from [forgenerd/blueprints](https://github.com/forgenerd/blueprints)); downloaded at startup and every 6 hours |
| `RUST_LOG` | `info` | Log level |

## Building from source

```sh
(cd web && pnpm install && pnpm build)   # the UI is embedded into the binary
cargo build --release
```

Run the tests with `cargo test`; they use an in-process fake of Docker and Caddy.

