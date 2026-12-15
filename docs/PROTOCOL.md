# The app ↔ helper link

The SDK's `Sidecar` gives both programs one end of a `SOCK_SEQPACKET` pair on
Linux (a datagram pair on hosts). One message is one packet, fields are split
by tabs, and a field that may contain a tab, newline or `%` is escaped as
`%XX`. The code is `proto/src/lib.rs`; both programs compile it.

Messages are ASCII-ish verbs followed by fields. The helper's messages are
events: the app never polls it with a request. The app's messages are commands.

## App → helper

| Message | Meaning |
|---|---|
| `login <user> <pass>` | connect and log in; sent only when the user asks |
| `cancel_login` | stop a login in progress; the helper drops that client |
| `logout` | drop the session, keep the helper alive |
| `search <query>` | run one search for 10 s; results stream back |
| `cancel_search` | stop the running search early |
| `download <user> <path> <size> [folder]` | queue a file; `folder` is the remote folder whose local subfolder it should keep |
| `download_file <user> <dir> <name> <size>` | queue one file picked in a folder view; the helper takes the exact remote path from its cached folder listing |
| `cancel <user> <path>` | cancel a queued or running transfer |
| `cancel_all` | cancel every active or queued transfer and forget them for reconnect |
| `clear` | forget every finished transfer |
| `browse <user>` | read the user's whole share; the helper answers with folder summaries |
| `folder <user> <dir>` | read one folder and stream its files |
| `download_dir <user> <dir>` | queue every direct file in one folder, into that folder's own local subfolder |
| `dir <path>` | set and create the download folder |
| `reconnect_now` | the network changed: probe the session or retry now instead of waiting for the backoff |
| `quit` | disconnect and exit |

`<user>`, `<path>` and `<query>` are escaped. The password is escaped too and
is zeroed when the page stops.

`login` runs on a helper thread: the helper keeps reading commands while the
server takes its time, and `cancel_login` drops the client that was trying.

## Helper → app

| Message | Meaning |
|---|---|
| `state connecting` | login started |
| `state online <user>` | logged in |
| `state offline <reason>` | not logged in; a reason may follow a refusal or a session loss |
| `search <query> begin 0` | a search started; the app clears its list |
| `hit <query> <user> <size> <bitrate> <slots> <speed> <path>` | one new file |
| `search <query> done <total>` | the window closed; `<total>` is every unique file seen, even past the 500 sent |
| `browse <user> begin` | a share browse started; the app clears its folder list |
| `bdir <user> <dir> <files> <bytes>` | one folder in that share, with its direct file count and size |
| `browse <user> done <dirs> <files>` | the whole share is listed |
| `browse <user> error <reason>` | the peer did not answer or the browse failed |
| `folder <user> <dir> begin <files> <bytes>` | one folder started; the app clears its file list |
| `bfile <user> <dir> <name> <size> <bitrate> <duration>` | one file in that folder |
| `folder <user> <dir> done <total>` | the folder is listed; only the first 500 files are sent |
| `folder <user> <dir> error <reason>` | the folder could not be read |
| `dl <token> <user> <path> <state> <bytes> <total> <speed> <note>` | a transfer was added or changed |
| `dl_remove <token>` | a transfer left the library's list |
| `dls_clear` | forget the whole transfer list (fresh login, logout, session loss without reconnect) |
| `log <text>` | one line for the user, shown as a toast |

Transfer states are `queued`, `active`, `paused`, `done`, `cancelled`,
`failed` and `timeout`. `<note>` carries a failure reason or a queue place.

A `download_dir` keeps the remote folder as a local subfolder: for
`@@abc\Music\Album\Song.flac`, with `~/Downloads/Soulseek` as the download
folder, the file lands in `~/Downloads/Soulseek/Album/Song.flac`. The folder's
own name is used, the share's `@@alias` root is dropped, and empty or `..`
pieces are ignored. A single `download` with the optional `<folder>` field uses
the same rule, so picking a file out of a folder view also lands in that
folder. `download_file` is the folder view's path: the helper already has the
peer's own spelling of `<dir>` and `<name>`, so it joins them itself instead of
trusting the app's reconstruction. Without either folder field, a file goes
straight into the download folder as before.

The helper drops a `hit` for a query that is not the current one, and keeps a
set of `(user, path, size)` so a later poll of the same result set sends
nothing twice. Events queue in the helper and flush as the socket has room, so
a fast search does not lose results when the app is busy drawing. Active
transfer progress is throttled to one `dl` update per second per token; state
changes and terminal states are sent at once.

The wanted queue is saved to `~/.local/share/cpz-soulseek/queue.tsv` (owner
account and unfinished files with their target folders) and restored when the
helper starts, so a helper crash or app restart resumes the transfers on the
next sign-in. A deliberate logout or a different account clears it.

## Adding a command

1. Add the verb to the table above.
2. Parse it in `Helper::handle` (`helper/src/main.rs`).
3. Push an event in `Helper` with `send`.
4. Read it in `App::handle` (`app/src/main.rs`) and ask for a redraw.

Keep every message under 2 KB: a host caps a datagram at that, and the app
sends one `hit` per line rather than a batch.
