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
| `download <user> <path> <size>` | queue a file; a finished row of the same file is replaced |
| `cancel <user> <path>` | cancel a queued or running transfer |
| `clear` | forget every finished transfer |
| `dir <path>` | set and create the download folder |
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
| `dl <token> <user> <path> <state> <bytes> <total> <speed> <note>` | a transfer was added or changed |
| `dl_remove <token>` | a transfer left the library's list |
| `dls_clear` | forget the whole transfer list (login, logout, session loss) |
| `log <text>` | one line for the user, shown as a toast |

Transfer states are `queued`, `active`, `paused`, `done`, `cancelled`,
`failed` and `timeout`. `<note>` carries a failure reason or a queue place.

The helper drops a `hit` for a query that is not the current one, and keeps a
set of `(user, path, size)` so a later poll of the same result set sends
nothing twice. Events queue in the helper and flush as the socket has room, so
a fast search does not lose results when the app is busy drawing.

## Adding a command

1. Add the verb to the table above.
2. Parse it in `Helper::handle` (`helper/src/main.rs`).
3. Push an event in `Helper` with `send`.
4. Read it in `App::handle` (`app/src/main.rs`) and ask for a redraw.

Keep every message under 2 KB: a host caps a datagram at that, and the app
sends one `hit` per line rather than a batch.
