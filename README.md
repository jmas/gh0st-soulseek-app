# cpz-soulseek

[![CI](https://github.com/jmas/gh0st-soulseek-app/actions/workflows/ci.yml/badge.svg)](https://github.com/jmas/gh0st-soulseek-app/actions/workflows/ci.yml)

A Soulseek client for the **M5Stack CardputerZero**, written in Rust on
**Gh0st SDK v1** and built on the
[`soulseek-rs`](https://github.com/michel/soulseek-rs) library.

Search the network, pick a file, queue it, and watch the transfer on the
device. The UI is a normal SDK app: the OS bars, the eight keys, the menu on
`8`, Help on `Fn+H`. Credentials live in the system keyring.

![the search page](docs/search.png)

The three crates mirror the picture below:

```text
app/     cpz-soulseek      the gh0st-app page
helper/  cpz-soulseekd     the Soulseek client process
proto/   the tab-separated link both compile
```

## Architecture

The SDK asks an app to **start no threads and keep no idle timers**, while the
Soulseek library is blocking: it owns sockets, transfer threads and a client
loop. So the app is shipped as two programs that meet over a socket pair:

```text
┌─────────────────────────────┐         ┌──────────────────────────────┐
│ cpz-soulseek                │  link   │ cpz-soulseekd                │
│  gh0st-app pages, keys,     │◀───────▶│  soulseek-rs-lib, sockets,   │
│  list, dialogs, keyring     │  proto  │  transfer threads            │
└─────────────────────────────┘         └──────────────────────────────┘
        started by the SDK's sidecar API, one message per packet
```

- `cpz-soulseek` is the first page. It opens no connection at start; pressing
  Connect/Enter starts the helper and asks it to log in.
- `cpz-soulseekd` is a sidecar. It inherits one end of a socket pair from the
  SDK, speaks the tab-separated protocol in [docs/PROTOCOL.md](docs/PROTOCOL.md),
  and exits when the link closes or the app dies (`PR_SET_PDEATHSIG`).
- The app registers the helper's fd with `cx.watch` and reaps it with
  `cx.adopt`; `Page::ready` drains events and `cx.redraw()` asks for a frame.
  No polling timer runs in the app.
- The package declares `X-Gh0st-Background=true`. With that default, or the
  user's switch in Settings > Apps, leaving the front or the screen going dark
  sends the app behind instead of freezing its cgroup. The helper is in that
  cgroup, so it keeps downloading and `Page::ready` keeps draining. With the
  permission off, the shell freezes the cgroup and transfers pause until the
  app returns.

## Build

Rust 1.98 or newer, as SDK v1 asks:

```sh
rustup target add aarch64-unknown-linux-musl
cargo build --release --target aarch64-unknown-linux-musl
```

`.cargo/config.toml` links the static musl binaries with `rust-lld`, tuned for
the Cortex-A53 without `aes`/`sha2` (the CM0's A53 lacks them). The two release
binaries are:

```text
target/aarch64-unknown-linux-musl/release/cpz-soulseek     ~1.5 MB
target/aarch64-unknown-linux-musl/release/cpz-soulseekd    ~0.9 MB
```

Pack the `.deb` (needs `dpkg-deb`; on macOS `brew install dpkg`):

```sh
./build-deb.sh
sudo apt install ./cpz-soulseek_0.1.0_arm64.deb
```

The package installs the app, the helper, the desktop file, the icon, and the
SDK and soulseek-rs licences. `X-Gh0st-Permissions=network` is the only
permission the app asks for.

### On the original CardputerZero OS

The binaries are static aarch64 Linux and the package uses the same
`/usr/share/APPLaunch` paths as Gh0st, so the `.deb` is built to run on M5's
stock firmware too. Without a Gh0st shell the SDK draws its own bars, opens the
panel (`/dev/fb_lcd`) and reads the keyboard itself; the stock launcher closes
the app on Esc held 3 s.

A few Gh0st features have no stock counterpart:

- `X-Gh0st-Background` is ignored by stock firmware. Keep the app in front
  while a transfer runs; background downloads are not guaranteed there.
- There may be no Secret Service keyring. The username is still remembered in
  `config.json`, but the password is asked again on each launch.
- Shell notices and system sounds have nothing to show or play them; the app's
  own toasts work.

This repository has been tested on Gh0st OS aarch64 and in the SDK simulator;
it has not been run on a stock CardputerZero image. The package is `arm64`, so
it needs the 64-bit stock system.

## Builds and releases

`.github/workflows/ci.yml` runs on every push to `main`, every pull request,
and on demand. It formats, lints, tests, builds the static arm64 binaries and
uploads the `.deb` as the `cpz-soulseek-arm64-deb` artifact. To build without a
commit, open **Actions → CI → Run workflow**; the artifact is on the run.

### A release from a tag

The normal path is a `v*` tag. From a clean `main`, one command does the whole
cut:

```sh
python3 scripts/release.py 0.1.1 --push
```

It checks that `main` is clean and current, bumps the workspace version in
`Cargo.toml` and `Cargo.lock`, `DEBIAN/control` and `app-builder.json`, commits
`Release 0.1.1`, creates the annotated tag `v0.1.1`, pushes `main` and the tag.
The tag starts `.github/workflows/release.yml`. Without `--push` it stops after
the local commit and tag and prints the two push commands instead.

The same by hand:

1. Set the same version in `Cargo.toml`, `DEBIAN/control` and
   `app-builder.json`, then refresh the lock with
   `cargo update --workspace`.
2. Commit, tag and push:

   ```sh
   git tag v0.1.1
   git push origin main
   git push origin v0.1.1
   ```

The release workflow checks the three versions against the tag, runs the tests,
builds the static arm64 `.deb`, and attaches `cpz-soulseek_0.1.1_arm64.deb` and
`SHA256SUMS` to the GitHub Release. A manual `workflow_dispatch` of the same
workflow remains only for retrying a release from `main`; a retry of an existing
tag replaces the release's assets and keeps its notes instead of failing.

### A dev build for the test server

A tag with a suffix is a **prerelease**. It uses the base version for the three
files and is marked prerelease on GitHub, so it never becomes "Latest":

```sh
python3 scripts/release.py 0.1.0-dev.1 --push
```

If the base (`0.1.0`) is already the tree's version, the script makes no
commit — it only creates and pushes `v0.1.0-dev.1`. The Release builds
`cpz-soulseek_0.1.0_arm64.deb` and marks the release **Pre-release**. That
`.deb` is the one to put on the dev server.

For a new base, `0.1.1-dev.1` bumps the files to `0.1.1` and tags the dev
build; the later stable `0.1.1` can tag the same commit. Do not submit a
prerelease to the M5/Gh0st store.

A GitHub Release is not a store listing: M5's and Gh0st's stores use the
submission in [Publishing to the store](#publishing-to-the-store), which needs
the same `.deb`.

## Run on a PC

The SDK's simulator needs macOS or Linux:

```sh
cargo build
./target/debug/cpz-soulseek --sim frames
```

(or `cargo run -p cpz-soulseek -- --sim frames`; the helper must be built too,
which `cargo build` does.)

`--sim` reads key scripts on stdin, one step per line, and writes a PNG per
new frame. To see the whole UI without an account or a network, point the app
at the fake helper:

```sh
CPZ_SOULSEEK_HELPER=$PWD/scripts/fake-helper.py \
  ./target/debug/cpz-soulseek --sim frames <<'EOF'
type testuser
tab
type hunter2
enter
wait 1200
type ambient
enter
wait 4200
enter
wait 800
d
wait 2500
EOF
```

The same script syntax works for taps: `down`, `enter`, `d`, `wait 500`.

## Using it

| Key | What it does |
|---|---|
| `Enter` on the login form | sign in; the password goes to the keyring on success |
| `Enter` on the first page | connect with the saved login |
| `5` / `Find` | focus the query field (or open it from Downloads) |
| `Enter` while typing | run the search; results stream in live |
| `↑` `↓` / `Fn+F` `Fn+X` | move through results or transfers |
| `Enter` on a result | queue the download and stay in the list |
| `Enter` in a folder | queue the selected file into that folder |
| `Enter` on a failed transfer | queue it again and resume its `.part` |
| `5` / `File` in a folder | queue the selected file |
| `7` / `All` in a folder | queue the whole folder |
| `6` / `Loads` | the transfer list, with per-file percentage |
| `7` / `Stop` | stop the running search, or cancel a selected transfer; in a folder it is `All`; while no search runs it is `History` |
| `Del` | cancel the selected transfer (asks first) |
| `8` → Cancel all transfers | stop every active or queued transfer (asks first) |
| `E` | clear the search results |
| `Bksp` | clear finished transfers |
| `8` | the app menu: folder actions, Search history, Clear results, Download location, Log out, Help, Close |
| `Fn+H` | Help, built from the page's commands |
| `Esc` | back one step; from Loads it returns to the folder or search it was opened from; on the first page, held 3 s, close the app |

`F`, `X`, `Z` and `C` are the four arrows, bare or with Fn, as everywhere in
Gh0st; no action is bound to them. The command letters avoid the arrow keys:
`G` connect, `S` find, `D` downloads, `R` search history, `P` download location,
`L` log out, `E` clear results. `Bksp` is only bound in the transfer list,
where nothing types, so it always edits the query while the search field has
focus. `PgUp`/`PgDn` (`Fn+L`/`Fn+M`) and `End` (`Fn+N`) move through a list.
Enter on a transfer that is still running does nothing: cancelling is the chip
on 7 or `Del`, and it asks first.

Completed transfers are kept in the list until `6` → Clear finished. A failed
download can be queued again with Enter; the library resumes its `.part`.

![the transfer list](docs/downloads.png)

### Search, folders and users

Search results are two lines: the file name, then the user, folder and
quality. The query and result count live in the top bar, so three results fit
and every row still carries the folder and bitrate.

While no search is running, `7` / History opens the saved queries. Enter
repeats the selected query, `Del` removes it, and menu → Clear history empties
the list. The last 20 queries are kept in
`soulseek.search_history` in the device config, newest first.

Select a result and open the menu on `8`:

- **Open folder** reads that result's folder and shows its files. The app
  shows the matching search hits at once and swaps in the full folder when the
  peer answers.
- **Download folder** queues the whole folder without opening it. The helper
  reads the folder, asks for its direct files, and adds them to the transfer
  list.
- **Browse user's folders** reads the user's share and lists every folder with
  its file count and size.

In a folder, `Enter` or `5` / File queues the selected file, and `7` / All or
the menu queues the whole folder. In the user's folder list, `Enter` opens the
selected folder. `Esc` goes back: from a folder to its user list when it was
opened there, otherwise to the search. Loads keeps that route too: opening it
from a folder and pressing `Esc` brings the folder back, and the folder keeps
its selection.

`Loads` uses the same two-line rows as search: the file name over the user,
speed and progress, with the percentage on the right. The top bar shows how
many transfers are active. Menu → **Cancel all transfers** stops everything
that is still active or queued, after one confirmation that names the count
and says the partial files will be deleted.

A folder download keeps the remote folder as its own folder inside the
download location. For `@@abc\Music\Album\Song.flac` and the default
`~/Downloads/Soulseek`, the file lands at
`~/Downloads/Soulseek/Album/Song.flac`: the selected folder's own name is used
and the share's `@@alias` root is dropped. A file picked inside a folder view
uses the same layout. A single result queued from search keeps the old flat
layout.

### Settings

- `~/.config/cardputerzero/config.json` holds the username, the download
  folder and the saved searches (`soulseek.username`, `soulseek.download_dir`,
  `soulseek.search_history`). The password is never written there.
- The keyring item is labelled `Soulseek login`, with the attributes
  `service=cpz-soulseek` and `user=<username>`.
- The default download folder is `~/Downloads/Soulseek`. Menu → Download
  location changes it; the helper is told at once.
- Files are saved by the library, with a resumable `<file>.part` beside the
  final name. A download survives an app restart only in the sense that
  re-queueing the same file resumes from the partial.

## Background

The `.desktop` file asks for `X-Gh0st-Background=true`, so the shell keeps the
app running behind another app and when the screen goes dark. The SDK stops
drawing and reading keys; the watched helper fd, and therefore `Page::ready`,
goes on. Transfers continue in the helper.

When the app is not in front, it reports through the shell instead of a toast:

| Event | Notice tag | Title |
|---|---|---|
| a search finished | `search` | Search finished |
| a download finished | `download` | Download complete |
| a download failed | `download-failed` | Download failed |
| the session dropped | `session` | Soulseek disconnected |

The same tag posted again replaces the earlier notice, so the notification
centre keeps the latest of each kind. In front, the same events are toasts and
sounds on the page.

The app does not call `keep_awake`: the screen may sleep while a transfer runs,
which is the point of running behind. If the user turns background execution
off for this app, the shell freezes the app's cgroup; the helper is in it, so
downloads pause until the app comes back.

## Stability and reconnects

The helper sends a Soulseek keepalive ping every minute, so an idle session
survives the server's own idle check as well as the router's NAT timeout. TCP
keepalive is set on the server socket too.

If the session is lost anyway, the helper keeps the login and a list of the
wanted downloads, retries with backoff (2 s up to 1 min), and on success queues
the unfinished files again. The library resumes each `.part`, so a transfer
continues where it stopped. The search results, open folder and transfer rows
stay on the page across the reconnect; unfinished rows are replaced in place
as soon as the helper queues them again, and finished ones remain in the list.
Only their peers' availability can change. A network change wakes the helper
at once instead of waiting out the backoff. A deliberate logout, a different
account, or a `Displaced` loss (another client logged in with the same name)
does not auto-retry.

The wanted queue is also saved to
`~/.local/share/cpz-soulseek/queue.tsv`, so if the helper process exits
unexpectedly the app restarts it (up to three times in a minute) and the
queue resumes on the next sign-in, even after an app restart. Active progress
sends and redraws are throttled to once a second per transfer.

The helper writes two logs in the app's data folder, each rotated to one old
file once it passes 2 MB:

```text
~/.local/share/cpz-soulseek/helper.log    state changes, logins, losses, reconnects
~/.local/share/cpz-soulseek/library.log   the Soulseek library's own log
```

If the app goes offline again, the last lines say whether the server closed
the socket, the login was refused, or the user's name was taken elsewhere.

## Publishing to the store

Gh0st's Store lists M5Stack's CardputerZero catalog: it reads the same
`registry.json` as M5's AppStore, so one submission to
[CardputerZero/packages](https://github.com/CardputerZero/packages) lists the
app in both stores.

The listing lives in [app-builder.json](app-builder.json): the title
**Soulseek**, share code **SLSK**, category Media, the three 320×170
screenshots in `store/`, the 256 px icon, MIT, and the `jmas` author. Its
permissions mark `network` and `external_display`; the sandbox's own list
stays in the desktop file as `X-Gh0st-Permissions=network`. The app runs
behind another app through `X-Gh0st-Background=true`, but installs no system
service, so the listing's `background_service` is false.

To submit a release:

1. Build the `.deb`:
   ```sh
   cargo build --release --target aarch64-unknown-linux-musl
   ./build-deb.sh
   ```
2. Log in to the developer CLI once. It needs Python 3, git and `dpkg-deb`:
   ```sh
   git clone https://github.com/CardputerZero/AppBuilder
   cd AppBuilder
   ./czdev login
   ```
3. From this repository, where `app-builder.json` and the `.deb` are:
   ```sh
   /path/to/AppBuilder/czdev publish --deb cpz-soulseek_0.1.0_arm64.deb
   ```
   It forks `CardputerZero/packages`, uploads the `.deb` to a release in your
   fork, and opens a pull request with the listing, screenshots and SHA-256.
4. CI validates the package. The first release waits for a person: post a
   short video of the app running on a real CardputerZero in the PR comments.
   Later version updates merge automatically once the checks pass.

The upload page at [dev.cardputer.cc](https://dev.cardputer.cc) is the
alternative to the CLI: it takes the same `app-builder.json` and `.deb` after
a GitHub login.

The authoritative rules are
[packages/docs/PUBLISHING.md](https://github.com/CardputerZero/packages/blob/main/docs/PUBLISHING.md),
the [app-builder.json schema](https://github.com/CardputerZero/AppBuilder/blob/main/docs/APP_BUILDER_JSON.md)
and, on the Gh0st side,
[docs/store.md](https://github.com/therezor/CardPuterZeroOS/blob/main/docs/store.md).


## What is here, and what is not

Working:

- login and session-loss reporting, with a Stop chip while connecting
- live text search with size, bitrate, free slots and peer speed
- saved search history with repeat and remove
- two-line results, with the folder, quality and peer visible under the name
- browse a user's folders, open one folder, or download it without opening it
- folder downloads keep their remote path as a local subfolder
- queue downloads, progress, speed, cancel, clear finished, retry
- background downloads and shell notices behind another app or a dark screen
- automatic reconnect with the search results kept and the transfer queue resumed
- keyring storage, download location setting, Help/menu, simulator

Not in this first version:

- sharing/uploading, the listener, folder requests for a whole subtree,
  wishlist, rooms and private messages (the library supports them; the UI does
  not expose them yet)
- more than one search at a time, and more than the first 500 hits of a search
- a keyring-unlock card when the keyring is locked: the app then asks for the
  password again

The helper logs in without a listener and shares nothing, so downloads from a
peer that is itself firewalled can fail; peers reachable directly work. Opening
a listener and mapping a port are the next step, along with sharing.

Adding a feature usually means one `match` arm in the helper's command parser,
one event shape in the protocol doc, and one page or list in the app.

## Licences

The app is MIT (`LICENSE`). It links Gh0st SDK v1, whose notices are shipped
as `gh0st-app-NOTICES.txt`, and `soulseek-rs-lib`, MIT, whose licence is
`soulseek-rs-LICENSE.txt`.

The icon is a pixel-art variation of the Soulseek phoenix, recolored for the
dark Gh0st tile. Soulseek is a trademark of its owners; this is an unofficial
client.
