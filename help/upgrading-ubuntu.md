# Upgrading Ubuntu

Ferrum runs on Ubuntu 22.04, 24.04 and 26.04 LTS. Moving a box to the next release with `do-release-upgrade` leaves a few things for Ferrum to put right, and it does that on its own.

## Before you start

Update Ferrum to 0.2.6 or later first, from the banner at the top of the panel or with `ferrum update`. Then run `do-release-upgrade`. A box upgraded before Ferrum was updated is still repaired: the repair runs once 0.2.6 is installed.

During the upgrade, Ubuntu warns that third-party sources have been disabled. That is expected. The nginx.org, PostgreSQL and Redis sources Ferrum added are among them, and Ferrum turns them back on.

## What Ferrum repairs

At its first start on the new release, Ferrum:

- points its nginx, PostgreSQL (PGDG) and Redis sources at the new release, enabled and signed by the keys already in `/etc/apt/keyrings`, and removes the disabled copies the upgrader left
- removes any source line an older Ferrum wrote without a release name
- upgrades nginx, PostgreSQL and Redis to the new release's builds and restarts each once; PostgreSQL keeps its major version
- installs the new release's ICU library for .NET apps (`libicu78` on 26.04) and restarts them
- checks that the firewall is still on when ufw is set to be enabled

Software the box does not have is skipped.

## While it runs

The panel and your apps keep working. Deploys, installs and anything else that needs apt wait until the repair is done.

When it finishes, the bell says so under "Ubuntu upgrade", and so does your phone if notifications are on. If a step fails, the notification names it with its error; the other steps still run, and Ferrum tries the failed one again at its next start.
