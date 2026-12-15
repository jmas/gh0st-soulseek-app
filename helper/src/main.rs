//! The network half of the CardputerZero Soulseek client.
//!
//! The SDK asks an app to start no threads and keep no idle timers, so the
//! blocking Soulseek library does not live inside the UI. It lives here,
//! in a helper the app starts as a sidecar. The app sends commands over the
//! socket pair and receives events back; this process owns the client, the
//! sockets and the transfer threads.
//!
//! Run by `cpz-soulseek`, never directly. The link's fd comes in
//! `CPZ_LINK_FD`.

use cpz_soulseek_proto as proto;
use soulseek_rs::types::{DownloadStatus, SessionLoss};
use soulseek_rs::{CancelHandle, Client, ClientSettings, SharedDirectory, SharedFileEntry};
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a search listens before it stops collecting, as the reference
/// client does. Results stream to the app while it runs.
const SEARCH_WINDOW: Duration = Duration::from_secs(10);
/// The helper's loop: read commands, poll state, flush events.
/// How often the client's accumulated state is read while online.
const POLL: Duration = Duration::from_millis(250);
/// Active transfers change bytes and speed every poll; send the app at most
/// one progress event per second, plus every state change straight away.
const DL_UPDATE: Duration = Duration::from_secs(1);
/// A queue file from a damaged or hostile source still has a bound.
const MAX_QUEUE_FILES: usize = 2000;
/// A peer can take a while to answer a browse or a folder request. The
/// library keeps its own pending entries, but gives no event when a peer
/// stays silent, so the helper sets its own limit.
const BROWSE_WINDOW: Duration = Duration::from_secs(20);
/// Traffic on the server link, even when a session is otherwise idle. TCP
/// keepalive alone keeps the NAT hole open; a ping every minute also keeps
/// the server's own idle check from calling the session dead.
const PING: Duration = Duration::from_secs(60);
/// The app keeps a bounded shortlist; sending more only walks memory.
const MAX_HITS: usize = 500;
/// A folder is a user action, not a search result: keep one folder's worth
/// of rows bounded, and queue at most this many in one go.
const MAX_FOLDER_FILES: usize = 500;
/// A share can hold thousands of folders. The app only needs a browsable
/// list, and a bounded one keeps the link and the list calm.
const MAX_BROWSE_DIRS: usize = 1000;

fn main() {
    init_logging();
    let Some(fd) = link_fd() else {
        eprintln!("cpz-soulseekd: CPZ_LINK_FD is not set");
        return;
    };
    log_event("helper start");
    // The app is our reason to exist: if it dies, go with it.
    #[cfg(target_os = "linux")]
    // SAFETY: prctl with PR_SET_PDEATHSIG is a plain syscall on this process.
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
    }

    let (done_tx, done_rx) = mpsc::channel();
    let (queue_owner, wanted, targets) = load_queue();
    let mut helper = Helper {
        fd,
        out: VecDeque::new(),
        client: None,
        download_dir: default_download_dir(),
        login_rx: None,
        login_cancel: None,
        login_user: String::new(),
        login_pass: String::new(),
        login_is_reconnect: false,
        wanted,
        targets,
        queue_owner,
        queue_dirty: false,
        pending_browse: None,
        pending_folder: None,
        browse_cache: None,
        folder_cache: None,
        auto_reconnect: false,
        reconnect_at: None,
        reconnect_tries: 0,
        last_ping: Instant::now(),
        ping_soon: false,
        search: None,
        pending: None,
        done_tx,
        done_rx,
        sent_hits: HashSet::new(),
        dl_sig: HashMap::new(),
        dl_sent_at: HashMap::new(),
        last_poll: Instant::now() - POLL,
        running: true,
    };

    while helper.running {
        loop {
            match proto::recv(fd) {
                proto::Recv::Message(m) => helper.handle(&m),
                proto::Recv::Empty => break,
                proto::Recv::Closed => {
                    helper.running = false;
                    break;
                }
            }
            if !helper.running {
                break;
            }
        }
        if !helper.running {
            break;
        }
        helper.poll();
        if helper.queue_dirty {
            helper.save_queue();
        }
        helper.flush();
        helper.wait();
    }
    if helper.queue_dirty {
        helper.save_queue();
    }
    // Dropping the client disconnects the server session cleanly.
    helper.client = None;
}

fn link_fd() -> Option<RawFd> {
    let n: RawFd = env::var("CPZ_LINK_FD").ok()?.parse().ok()?;
    // SAFETY: fcntl says whether the fd the app passed is open.
    (n >= 3 && unsafe { libc::fcntl(n, libc::F_GETFD) } >= 0).then_some(n)
}

fn default_download_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("Downloads/Soulseek")
}

fn app_dir() -> Option<PathBuf> {
    let home = env::var_os("HOME")?;
    let dir = PathBuf::from(home).join(".local/share/cpz-soulseek");
    let _ = std::fs::create_dir_all(&dir);
    Some(dir)
}

fn queue_path() -> Option<PathBuf> {
    Some(app_dir()?.join("queue.tsv"))
}

/// The unfinished transfer queue survives a helper crash or app restart.
/// The first line names its account; each following line is one file.
fn encode_queue(owner: &str, wanted: &[Wanted]) -> String {
    let mut out = format!("owner\t{}\n", proto::esc(owner));
    for w in wanted {
        out.push_str(&format!(
            "file\t{}\t{}\t{}\t{}\n",
            proto::esc(&w.user),
            proto::esc(&w.path),
            w.size,
            proto::esc(&w.dir.to_string_lossy())
        ));
    }
    out
}

fn decode_queue(text: &str) -> (String, Vec<Wanted>) {
    let mut owner = String::new();
    let mut wanted = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields.as_slice() {
            ["owner", value] => owner = proto::unesc(value),
            ["file", user, path, size, dir] if wanted.len() < MAX_QUEUE_FILES => {
                let Ok(size) = size.parse::<u64>() else {
                    continue;
                };
                if user.is_empty() || path.is_empty() {
                    continue;
                }
                wanted.push(Wanted {
                    user: proto::unesc(user),
                    path: proto::unesc(path),
                    size,
                    dir: PathBuf::from(proto::unesc(dir)),
                });
            }
            _ => {}
        }
    }
    (owner, wanted)
}

/// Reads the saved queue, with the target map rebuilt from each row.
fn load_queue() -> (String, Vec<Wanted>, HashMap<(String, String), PathBuf>) {
    let text = queue_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default();
    let (owner, wanted) = decode_queue(&text);
    let targets = wanted
        .iter()
        .map(|w| ((w.user.clone(), w.path.clone()), w.dir.clone()))
        .collect();
    (owner, wanted, targets)
}

/// Keeps one old log beside a log that grew past 2 MB.
fn rotate_log(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len() > 2 * 1024 * 1024
    {
        let old = path.with_extension("log.1");
        let _ = std::fs::rename(path, old);
    }
}

/// The library's own log, in the app's data folder, so `report` and
/// `session_loss` are not lost with the journal.
fn init_logging() {
    let Some(dir) = app_dir() else {
        return;
    };
    let library_log = dir.join("library.log");
    rotate_log(&library_log);
    // SAFETY: main has not started a thread yet; these are read once by the
    // library's logger on its first use.
    unsafe {
        if env::var_os("LOG_FILE").is_none() {
            env::set_var("LOG_FILE", library_log);
        }
        if env::var_os("LOG_LEVEL").is_none() && env::var_os("RUST_LOG").is_none() {
            env::set_var("LOG_LEVEL", "info");
        }
    }
}

/// One line about what the helper did. Kept small and rotated once, so a
/// device that runs for a week still has the last failure in the log.
fn log_event(msg: &str) {
    let Some(dir) = app_dir() else {
        return;
    };
    let path = dir.join("helper.log");
    rotate_log(&path);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(file, "{now} {msg}");
    }
}

/// Fills a password's bytes before it is replaced.
fn wipe(text: &mut String) {
    // SAFETY: writing zero bytes over the string's live buffer, then
    // clearing it through the normal API.
    unsafe {
        for byte in text.as_mut_vec() {
            std::ptr::write_volatile(byte, 0);
        }
    }
    text.clear();
}

#[derive(Clone)]
struct Wanted {
    user: String,
    path: String,
    size: u64,
    /// The local directory this file was first queued into. A folder
    /// download keeps its subfolder across a reconnect or a retry.
    dir: PathBuf,
}

struct SearchRun {
    query: String,
    cancel: Arc<AtomicBool>,
    sent: usize,
    total: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FolderAsk {
    /// The app is opening the folder and wants its files.
    View,
    /// The app asked to download the folder without showing it.
    Download,
}

struct PendingBrowse {
    user: String,
    deadline: Instant,
}

struct PendingFolder {
    user: String,
    dir: String,
    ask: FolderAsk,
    deadline: Instant,
}

/// A folder the helper has read: the name the app asked for and the name
/// the peer used, so a retry or a path match can use the authoritative one.
struct FolderData {
    user: String,
    requested: String,
    actual: String,
    files: Vec<SharedFileEntry>,
}

struct Helper {
    fd: RawFd,
    out: VecDeque<Vec<String>>,
    client: Option<Arc<Client>>,
    download_dir: PathBuf,
    /// A login running on its own thread: the UI stays responsive while the
    /// server takes its time, and Cancel drops the client.
    login_rx: Option<Receiver<Result<Client, String>>>,
    login_cancel: Option<CancelHandle>,
    login_user: String,
    login_pass: String,
    login_is_reconnect: bool,
    /// Downloads to put back after a reconnect. The library's rows die with
    /// its client; these do not.
    wanted: Vec<Wanted>,
    /// The account the saved queue belongs to.
    queue_owner: String,
    queue_dirty: bool,
    /// Where a file went, even after its transfer left `wanted`: a retry
    /// from the app should land in the same folder again.
    targets: HashMap<(String, String), PathBuf>,
    pending_browse: Option<PendingBrowse>,
    pending_folder: Option<PendingFolder>,
    browse_cache: Option<(String, Vec<SharedDirectory>)>,
    folder_cache: Option<FolderData>,
    auto_reconnect: bool,
    reconnect_at: Option<Instant>,
    reconnect_tries: u32,
    last_ping: Instant,
    ping_soon: bool,
    search: Option<SearchRun>,
    /// A search asked for while another was still winding down.
    pending: Option<String>,
    done_tx: Sender<(String, Option<String>)>,
    done_rx: Receiver<(String, Option<String>)>,
    sent_hits: HashSet<(String, String, u64)>,
    dl_sig: HashMap<u32, String>,
    dl_sent_at: HashMap<u32, Instant>,
    last_poll: Instant,
    running: bool,
}

impl Helper {
    fn send(&mut self, fields: &[&str]) {
        self.out
            .push_back(fields.iter().map(|s| s.to_string()).collect());
    }

    fn send_owned(&mut self, fields: Vec<String>) {
        self.out.push_back(fields);
    }

    fn flush(&mut self) {
        while let Some(message) = self.out.front() {
            let bytes: usize =
                message.iter().map(String::len).sum::<usize>() + message.len().saturating_sub(1);
            if bytes > proto::MAX {
                // Never let one oversized line jam everything after it.
                self.out.pop_front();
                continue;
            }
            let fields: Vec<&str> = message.iter().map(String::as_str).collect();
            if !proto::send(self.fd, &fields) {
                break;
            }
            self.out.pop_front();
        }
    }

    fn remember_wanted(&mut self, user: &str, path: &str, size: u64, dir: PathBuf) {
        if let Some(w) = self
            .wanted
            .iter_mut()
            .find(|w| w.user == user && w.path == path)
        {
            w.size = size;
            w.dir = dir;
            self.queue_dirty = true;
            return;
        }
        if self.wanted.len() < MAX_QUEUE_FILES {
            self.wanted.push(Wanted {
                user: user.to_string(),
                path: path.to_string(),
                size,
                dir,
            });
            self.queue_dirty = true;
        }
    }

    fn forget_wanted(&mut self, user: &str, path: &str) {
        let before = self.wanted.len();
        self.wanted.retain(|w| !(w.user == user && w.path == path));
        if self.wanted.len() != before {
            self.queue_dirty = true;
        }
    }

    fn save_queue(&mut self) {
        self.queue_dirty = false;
        let Some(path) = queue_path() else {
            return;
        };
        let tmp = path.with_extension("tmp");
        let text = encode_queue(&self.queue_owner, &self.wanted);
        if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    fn requeue_wanted(&mut self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let items = self.wanted.clone();
        let mut queued = 0;
        for w in items {
            let _ = std::fs::create_dir_all(&w.dir);
            if client
                .download(w.path, w.user, w.size, w.dir.to_string_lossy().into_owned())
                .is_ok()
            {
                queued += 1;
            }
        }
        if queued > 0 {
            log_event(&format!("requeued {queued} downloads after reconnect"));
        }
    }

    /// Sleeps until the app says something or the next state poll is due.
    /// No work and no session means a long wait, so a logged-out helper
    /// costs a wake twice a second at most.
    fn wait(&self) {
        let timeout = if !self.out.is_empty() {
            20
        } else if self.login_rx.is_some() {
            100
        } else if self.client.is_none() && self.search.is_none() {
            500
        } else {
            let left = POLL.saturating_sub(self.last_poll.elapsed());
            (left.as_millis() as i64).clamp(20, 500)
        };
        let mut pfd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, no signal mask.
        unsafe {
            libc::poll(&mut pfd, 1, timeout as libc::c_int);
        }
    }

    fn handle(&mut self, m: &[String]) {
        let Some(verb) = m.first().map(String::as_str) else {
            return;
        };
        match verb {
            "login" => {
                let user = m.get(1).map(|s| proto::unesc(s)).unwrap_or_default();
                let pass = m.get(2).map(|s| proto::unesc(s)).unwrap_or_default();
                self.start_login(user, pass);
            }
            "cancel_login" => {
                self.cancel_login();
                self.send(&["state", "offline", "Sign-in cancelled"]);
            }
            "logout" => self.logout(),
            "search" => {
                let query = m.get(1).map(|s| proto::unesc(s)).unwrap_or_default();
                self.start_search(query);
            }
            "cancel_search" => {
                self.pending = None;
                if let Some(s) = &self.search {
                    s.cancel.store(true, Ordering::Relaxed);
                }
            }
            "reconnect_now" => self.nudge(),
            "download" => {
                let user = m.get(1).map(|s| proto::unesc(s)).unwrap_or_default();
                let path = m.get(2).map(|s| proto::unesc(s)).unwrap_or_default();
                let size = m.get(3).and_then(|v| v.parse().ok()).unwrap_or(0);
                let folder = m.get(4).map(|s| proto::unesc(s));
                self.download(user, path, size, folder);
            }
            "download_dir" => {
                let user = m.get(1).map(|s| proto::unesc(s)).unwrap_or_default();
                let dir = m.get(2).map(|s| proto::unesc(s)).unwrap_or_default();
                self.download_dir(user, dir);
            }
            "download_file" => {
                let user = m.get(1).map(|s| proto::unesc(s)).unwrap_or_default();
                let dir = m.get(2).map(|s| proto::unesc(s)).unwrap_or_default();
                let name = m.get(3).map(|s| proto::unesc(s)).unwrap_or_default();
                let size = m.get(4).and_then(|v| v.parse().ok()).unwrap_or(0);
                self.download_file(user, dir, name, size);
            }
            "browse" => {
                let user = m.get(1).map(|s| proto::unesc(s)).unwrap_or_default();
                self.browse_user(user);
            }
            "folder" => {
                let user = m.get(1).map(|s| proto::unesc(s)).unwrap_or_default();
                let dir = m.get(2).map(|s| proto::unesc(s)).unwrap_or_default();
                self.open_folder(user, dir);
            }
            "cancel" => {
                let user = m.get(1).map(|s| proto::unesc(s)).unwrap_or_default();
                let path = m.get(2).map(|s| proto::unesc(s)).unwrap_or_default();
                self.cancel(user, path);
            }
            "cancel_all" => self.cancel_all(),
            "clear" => self.clear_finished(),
            "dir" => {
                if let Some(dir) = m.get(1).map(|s| proto::unesc(s)) {
                    self.download_dir = PathBuf::from(dir);
                    let _ = std::fs::create_dir_all(&self.download_dir);
                }
            }
            "quit" => self.running = false,
            _ => {}
        }
    }

    fn start_login(&mut self, user: String, pass: String) {
        self.start_login_inner(user, pass, false);
    }

    fn nudge(&mut self) {
        self.ping_soon = true;
        if self.client.is_none()
            && self.login_rx.is_none()
            && self.auto_reconnect
            && !self.login_user.is_empty()
            && !self.login_pass.is_empty()
        {
            self.reconnect_tries = 0;
            self.reconnect_at = Some(Instant::now());
            log_event("network changed; reconnect now");
        }
    }

    fn start_login_inner(&mut self, user: String, pass: String, reconnect: bool) {
        self.reset_session();
        if !reconnect
            && !self.queue_owner.is_empty()
            && self.queue_owner != user
            && (!self.login_user.is_empty() || !self.wanted.is_empty())
        {
            // Another account must not inherit the previous account's queue.
            self.wanted.clear();
            self.targets.clear();
            self.queue_dirty = true;
        }
        if (!reconnect || self.queue_owner.is_empty()) && self.queue_owner != user {
            self.queue_owner = user.clone();
            self.queue_dirty = true;
        }
        self.login_user = user.clone();
        self.login_pass = pass;
        self.login_is_reconnect = reconnect;
        self.auto_reconnect = reconnect;
        self.reconnect_at = None;
        self.reconnect_tries = 0;
        log_event(&format!("login start user={} reconnect={reconnect}", user));
        if !reconnect {
            // A reconnect keeps the app's transfer rows until new tokens
            // replace them; a fresh login or logout starts from nothing.
            self.send(&["dls_clear"]);
        }
        self.send(&[
            "state",
            if reconnect {
                "reconnecting"
            } else {
                "connecting"
            },
            if reconnect { "Trying to reconnect" } else { "" },
        ]);
        self.flush();
        let settings = ClientSettings {
            enable_listen: false,
            shared_directories: Vec::new(),
            ..ClientSettings::new(user, self.login_pass.clone())
        };
        let client = Client::with_settings(settings);
        let cancel = client.cancel_handle();
        let (tx, rx) = mpsc::channel();
        self.login_rx = Some(rx);
        self.login_cancel = Some(cancel);
        thread::spawn(move || {
            let mut client = client;
            let result = client.connect().and_then(|()| client.login());
            match result {
                Ok(true) => {
                    let _ = tx.send(Ok(client));
                }
                Ok(false) => {
                    let _ = tx.send(Err("rejected: the server refused the login".into()));
                }
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                }
            }
        });
    }

    fn schedule_reconnect(&mut self, reason: &str) {
        // Cap the wait at a minute so a returning network is noticed quickly.
        const DELAYS: [u64; 6] = [2, 5, 10, 20, 30, 60];
        let index = (self.reconnect_tries as usize).min(DELAYS.len() - 1);
        let secs = DELAYS[index];
        self.reconnect_tries = self.reconnect_tries.saturating_add(1);
        self.reconnect_at = Some(Instant::now() + Duration::from_secs(secs));
        let note = format!("{reason}; retrying in {secs}s");
        log_event(&format!("reconnect scheduled: {note}"));
        self.send(&["state", "reconnecting", &proto::esc(&note)]);
    }

    fn cancel_login(&mut self) {
        self.reset_session();
        self.auto_reconnect = false;
        self.reconnect_at = None;
        self.reconnect_tries = 0;
        self.login_is_reconnect = false;
        log_event("login cancelled by the app");
    }

    fn poll_login(&mut self) {
        let Some(rx) = &self.login_rx else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                let reconnect = self.login_is_reconnect;
                self.login_rx = None;
                self.login_cancel = None;
                self.login_is_reconnect = false;
                log_event("login thread stopped");
                if reconnect && self.auto_reconnect {
                    self.schedule_reconnect("the login helper stopped");
                } else {
                    self.auto_reconnect = false;
                    self.send(&["state", "offline", "The login helper stopped"]);
                }
                return;
            }
        };
        let reconnect = self.login_is_reconnect;
        self.login_rx = None;
        self.login_cancel = None;
        self.login_is_reconnect = false;
        match result {
            Ok(client) => {
                let _ = std::fs::create_dir_all(&self.download_dir);
                self.client = Some(Arc::new(client));
                self.last_ping = Instant::now();
                self.reconnect_at = None;
                self.reconnect_tries = 0;
                self.auto_reconnect = true;
                log_event(&format!(
                    "login ok user={} reconnect={reconnect}",
                    self.login_user
                ));
                let user = self.login_user.clone();
                self.send(&["state", "online", &proto::esc(&user)]);
                self.requeue_wanted();
            }
            Err(e) => {
                log_event(&format!("login failed: {e}"));
                if reconnect && self.auto_reconnect && !e.starts_with("rejected:") {
                    self.schedule_reconnect(&e);
                } else {
                    self.auto_reconnect = false;
                    self.reconnect_at = None;
                    self.send(&["state", "offline", &proto::esc(&e)]);
                }
            }
        }
    }

    fn logout(&mut self) {
        self.auto_reconnect = false;
        self.reconnect_at = None;
        self.reconnect_tries = 0;
        self.login_is_reconnect = false;
        self.wanted.clear();
        self.queue_owner.clear();
        self.queue_dirty = true;
        self.targets.clear();
        self.pending_browse = None;
        self.pending_folder = None;
        self.browse_cache = None;
        self.folder_cache = None;
        self.login_user.clear();
        wipe(&mut self.login_pass);
        log_event("logout");
        self.reset_session();
        self.send(&["dls_clear"]);
        self.send(&["state", "offline", ""]);
    }

    /// Drops the client and everything tied to its session, without
    /// telling the app. The login name and password stay for a reconnect;
    /// the download list stays so it can be queued again. A search thread
    /// still holding an Arc sees the cancel flag and lets go within its
    /// 100 ms poll; the Client drops and disconnects then.
    fn reset_session(&mut self) {
        if let Some(cancel) = self.login_cancel.take() {
            cancel.cancel();
        }
        self.login_rx = None;
        if let Some(s) = &self.search {
            s.cancel.store(true, Ordering::Relaxed);
        }
        self.search = None;
        self.pending = None;
        self.pending_browse = None;
        self.pending_folder = None;
        self.browse_cache = None;
        self.folder_cache = None;
        self.sent_hits.clear();
        self.dl_sig.clear();
        self.dl_sent_at.clear();
        if let Some(client) = self.client.take() {
            // A search thread may still hold the Arc. Let it see the cancel
            // flag and finish, so the old session is gone before a new
            // login can displace it.
            for _ in 0..50 {
                if Arc::strong_count(&client) <= 1 {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    fn start_search(&mut self, query: String) {
        let query = query.trim().to_string();
        if query.is_empty() {
            return;
        }
        let Some(client) = self.client.clone() else {
            self.send(&["log", "Not connected"]);
            return;
        };
        if self.search.is_some() {
            // The old search's cancel is already on the way; run this one
            // as soon as the old thread answers.
            self.pending = Some(query);
            return;
        }
        let _ = client.forget_search(&query);
        self.sent_hits.clear();
        let cancel = Arc::new(AtomicBool::new(false));
        self.search = Some(SearchRun {
            query: query.clone(),
            cancel: cancel.clone(),
            sent: 0,
            total: 0,
        });
        self.send(&["search", &proto::esc(&query), "begin", "0"]);
        let done = self.done_tx.clone();
        let thread_query = query.clone();
        thread::spawn(move || {
            let result = client.search_with_cancel(&thread_query, SEARCH_WINDOW, Some(cancel));
            let error = result.err().map(|e| e.to_string());
            let _ = done.send((thread_query, error));
        });
    }

    fn finish_search(&mut self) {
        self.poll_hits();
        if let Some(search) = self.search.take() {
            self.send(&[
                "search",
                &proto::esc(&search.query),
                "done",
                &search.total.to_string(),
            ]);
        }
        self.sent_hits.clear();
        if let Some(next) = self.pending.take() {
            self.start_search(next);
        }
    }

    /// Sends every result not sent yet for the current search.
    fn poll_hits(&mut self) {
        let Some(search) = &self.search else {
            return;
        };
        let Some(client) = &self.client else {
            return;
        };
        let query = search.query.clone();
        // The count comes from the cheap accessor, so a search that fills
        // the cap costs no clone of the thousands behind it.
        let total_now = search_total(client, &query);
        let mut sent = search.sent;
        let total = search.total.max(total_now);
        let mut batch = Vec::new();
        if sent < MAX_HITS {
            let results = client.get_search_results(&query);
            'files: for result in &results {
                for file in &result.files {
                    if sent >= MAX_HITS {
                        break 'files;
                    }
                    let user = if file.username.is_empty() {
                        result.username.clone()
                    } else {
                        file.username.clone()
                    };
                    let key = (user.clone(), file.name.clone(), file.size);
                    if !self.sent_hits.insert(key) {
                        continue;
                    }
                    sent += 1;
                    let bitrate = file.attribs.get(&0).copied().unwrap_or(0);
                    let fields = vec![
                        "hit".to_string(),
                        proto::esc(&query),
                        proto::esc(&user),
                        file.size.to_string(),
                        bitrate.to_string(),
                        result.slots.to_string(),
                        result.speed.to_string(),
                        proto::esc(&file.name),
                    ];
                    // A hostile peer can send an enormous path. Keep it
                    // from jamming the queue: one hit that does not fit is
                    // dropped, and the rest of the search goes on.
                    let bytes: usize =
                        fields.iter().map(String::len).sum::<usize>() + fields.len() - 1;
                    if bytes <= proto::MAX {
                        batch.push(fields);
                    }
                }
            }
        }
        for message in batch {
            self.send_owned(message);
        }
        if let Some(search) = self.search.as_mut() {
            search.sent = sent;
            search.total = total;
        }
    }

    /// One file picked in a folder view. The helper uses the folder listing
    /// it already has, so the remote path comes from the peer's own spelling
    /// rather than from the app's reconstruction.
    fn download_file(&mut self, user: String, dir: String, name: String, size: u64) {
        let found = self
            .cached_folder(&user, &dir)
            .or_else(|| self.cached_browse_dir(&user, &dir));
        let actual = found.map_or(dir, |data| data.actual);
        let path = join_remote(&actual, &name);
        let target = local_folder(&self.download_dir, &actual);
        log_event(&format!(
            "download file user={user} dir={actual} name={name}"
        ));
        self.queue_one(&user, &path, size, target, true);
    }

    fn download(&mut self, user: String, path: String, size: u64, folder: Option<String>) {
        let target = match folder {
            Some(dir) if !dir.is_empty() => local_folder(&self.download_dir, &dir),
            _ => self
                .targets
                .get(&(user.clone(), path.clone()))
                .cloned()
                .unwrap_or_else(|| self.download_dir.clone()),
        };
        self.queue_one(&user, &path, size, target, true);
    }

    /// Queues one file into `dir`. `announce` is false for a folder, where
    /// the app gets one summary instead of a toast per track.
    fn queue_one(
        &mut self,
        user: &str,
        path: &str,
        size: u64,
        dir: PathBuf,
        announce: bool,
    ) -> bool {
        self.remember_wanted(user, path, size, dir.clone());
        self.targets
            .insert((user.to_string(), path.to_string()), dir.clone());
        let Some(client) = self.client.clone() else {
            if announce {
                self.send(&["log", "Queued for the next connection"]);
            }
            log_event(&format!("download remembered offline {}", basename(path)));
            return true;
        };
        let _ = std::fs::create_dir_all(&dir);
        // A retry after a failure replaces the dead row rather than stacking
        // a second one beside it.
        for d in client.get_all_downloads() {
            if d.username == user && d.filename == path && d.is_finished() {
                let _ = client.remove_download(&d.username, &d.filename);
            }
        }
        let local = dir.to_string_lossy().into_owned();
        match client.download(path.to_string(), user.to_string(), size, local) {
            Ok(_) => {
                let name = basename(path);
                if announce {
                    self.send(&["log", &proto::esc(&format!("Queued {name}"))]);
                }
                log_event(&format!("download queued {name}"));
                true
            }
            Err(e) => {
                self.forget_wanted(user, path);
                if announce {
                    self.send(&["log", &proto::esc(&format!("Could not queue: {e}"))]);
                }
                log_event(&format!("download queue failed: {e}"));
                false
            }
        }
    }

    /// Reads one folder if needed and queues every direct file in it, all
    /// inside a local folder named after the remote one.
    fn download_dir(&mut self, user: String, dir: String) {
        if dir.is_empty() {
            self.send(&["log", "That file has no folder to download"]);
            return;
        }
        if let Some(data) = self.cached_folder(&user, &dir) {
            self.queue_folder(&data);
            return;
        }
        if let Some(d) = self.cached_browse_dir(&user, &dir) {
            self.queue_folder(&d);
            return;
        }
        if !self.request_folder(&user, &dir, FolderAsk::Download) {
            return;
        }
        self.send(&["log", "Reading folder…"]);
    }

    fn browse_user(&mut self, user: String) {
        if user.is_empty() {
            return;
        }
        let Some(client) = self.client.clone() else {
            self.send(&["log", "Not connected"]);
            return;
        };
        match client.browse_user(&user) {
            Ok(()) => {
                log_event(&format!("browse start user={user}"));
                self.pending_browse = Some(PendingBrowse {
                    user,
                    deadline: Instant::now() + BROWSE_WINDOW,
                });
            }
            Err(e) => {
                self.send(&["log", &proto::esc(&format!("Could not browse: {e}"))]);
            }
        }
    }

    fn open_folder(&mut self, user: String, dir: String) {
        if let Some(data) = self.cached_folder(&user, &dir) {
            self.send_folder(&data);
            return;
        }
        if let Some(d) = self.cached_browse_dir(&user, &dir) {
            self.send_folder(&d);
            return;
        }
        if self.request_folder(&user, &dir, FolderAsk::View) {
            self.send(&["log", "Reading folder…"]);
        }
    }

    fn request_folder(&mut self, user: &str, dir: &str, ask: FolderAsk) -> bool {
        let Some(client) = self.client.clone() else {
            self.send(&["log", "Not connected"]);
            return false;
        };
        match client.request_folder_contents(user, dir) {
            Ok(()) => {
                self.pending_folder = Some(PendingFolder {
                    user: user.to_string(),
                    dir: dir.to_string(),
                    ask,
                    deadline: Instant::now() + BROWSE_WINDOW,
                });
                log_event(&format!("folder request user={user} dir={dir}"));
                true
            }
            Err(e) => {
                self.send(&["log", &proto::esc(&format!("Could not read folder: {e}"))]);
                false
            }
        }
    }

    fn cached_folder(&self, user: &str, dir: &str) -> Option<FolderData> {
        let data = self.folder_cache.as_ref()?;
        if data.user != user {
            return None;
        }
        if same_dir(&data.requested, dir) || same_dir(&data.actual, dir) {
            Some(FolderData {
                user: data.user.clone(),
                requested: data.requested.clone(),
                actual: data.actual.clone(),
                files: data.files.clone(),
            })
        } else {
            None
        }
    }

    fn cached_browse_dir(&mut self, user: &str, dir: &str) -> Option<FolderData> {
        let (cached_user, dirs) = self.browse_cache.as_ref()?;
        if cached_user != user {
            return None;
        }
        let found = find_directory(dirs, dir)?;
        let data = FolderData {
            user: user.to_string(),
            requested: dir.to_string(),
            actual: found.name.clone(),
            files: found.files.clone(),
        };
        self.folder_cache = Some(FolderData {
            user: data.user.clone(),
            requested: data.requested.clone(),
            actual: data.actual.clone(),
            files: data.files.clone(),
        });
        Some(data)
    }

    fn send_folder(&mut self, data: &FolderData) {
        let mut files = data.files.clone();
        files.sort_by_key(|a| a.name.to_lowercase());
        let total = files.len();
        let bytes: u64 = files.iter().map(|f| f.size).sum();
        self.send(&[
            "folder",
            &proto::esc(&data.user),
            &proto::esc(&data.actual),
            "begin",
            &total.to_string(),
            &bytes.to_string(),
        ]);
        for file in files.iter().take(MAX_FOLDER_FILES) {
            let bitrate = file.attribute(0).unwrap_or(0);
            let duration = file.attribute(1).unwrap_or(0);
            self.send(&[
                "bfile",
                &proto::esc(&data.user),
                &proto::esc(&data.actual),
                &proto::esc(&file.name),
                &file.size.to_string(),
                &bitrate.to_string(),
                &duration.to_string(),
            ]);
        }
        self.send(&[
            "folder",
            &proto::esc(&data.user),
            &proto::esc(&data.actual),
            "done",
            &total.to_string(),
        ]);
    }

    fn queue_folder(&mut self, data: &FolderData) {
        if data.files.is_empty() {
            self.send(&["log", "That folder is empty or not shared"]);
            return;
        }
        let target = local_folder(&self.download_dir, &data.actual);
        if let Err(e) = std::fs::create_dir_all(&target) {
            self.send(&[
                "log",
                &proto::esc(&format!("Could not create the folder: {e}")),
            ]);
            return;
        }
        let Some(client) = self.client.clone() else {
            self.send(&["log", "Not connected"]);
            return;
        };
        let present: HashSet<(String, String)> = client
            .get_all_downloads()
            .into_iter()
            .filter(|d| !d.is_finished() || matches!(d.status, DownloadStatus::Completed))
            .map(|d| (d.username, d.filename))
            .collect();
        let mut queued = 0;
        let mut skipped = 0;
        for file in data.files.iter().take(MAX_FOLDER_FILES) {
            let path = join_remote(&data.actual, &file.name);
            if present.contains(&(data.user.clone(), path.clone())) {
                skipped += 1;
                continue;
            }
            if self.queue_one(&data.user, &path, file.size, target.clone(), false) {
                queued += 1;
            }
        }
        let name = basename(&data.actual);
        let extra = if data.files.len() > MAX_FOLDER_FILES {
            format!(" (first {MAX_FOLDER_FILES} of {})", data.files.len())
        } else if skipped > 0 {
            format!(", {skipped} already listed")
        } else {
            String::new()
        };
        let files = if queued == 1 { "file" } else { "files" };
        self.send(&[
            "log",
            &proto::esc(&format!("Queued {queued} {files} into {name}{extra}")),
        ]);
        log_event(&format!(
            "folder queued user={} dir={} files={queued} skipped={skipped}",
            data.user, data.actual
        ));
    }

    fn cancel(&mut self, user: String, path: String) {
        self.forget_wanted(&user, &path);
        let Some(client) = &self.client else {
            return;
        };
        if client.cancel_download(&user, &path) {
            self.send(&["log", "Transfer cancelled"]);
            log_event(&format!("download cancelled {}", basename(&path)));
        }
    }

    fn cancel_all(&mut self) {
        let Some(client) = self.client.clone() else {
            self.send(&["log", "Not connected"]);
            return;
        };
        let downloads = client.get_all_downloads();
        let mut cancelled = 0;
        for d in downloads {
            if d.is_finished() {
                continue;
            }
            self.forget_wanted(&d.username, &d.filename);
            if client.cancel_download(&d.username, &d.filename) {
                cancelled += 1;
            }
        }
        let word = if cancelled == 1 {
            "transfer"
        } else {
            "transfers"
        };
        self.send(&["log", &proto::esc(&format!("Cancelled {cancelled} {word}"))]);
        log_event(&format!("cancel all: {cancelled} transfers"));
    }

    fn clear_finished(&mut self) {
        let Some(client) = &self.client else {
            return;
        };
        for d in client.get_all_downloads() {
            if d.is_finished() {
                let _ = client.remove_download(&d.username, &d.filename);
            }
        }
    }

    fn poll_browse(&mut self) {
        let Some(pending) = self.pending_browse.as_ref() else {
            return;
        };
        let user = pending.user.clone();
        let deadline = pending.deadline;
        let Some(client) = self.client.clone() else {
            self.pending_browse = None;
            return;
        };
        if let Some(dirs) = client.take_browse_result(&user) {
            self.pending_browse = None;
            self.finish_browse(user, dirs);
        } else if Instant::now() >= deadline {
            self.pending_browse = None;
            let note = format!("{user} did not answer the browse request");
            self.send(&["browse", &proto::esc(&user), "error", &proto::esc(&note)]);
            log_event(&format!("browse timeout user={user}"));
        }
    }

    fn finish_browse(&mut self, user: String, mut dirs: Vec<SharedDirectory>) {
        dirs.sort_by_key(|a| a.name.to_lowercase());
        let dir_count = dirs.len();
        let file_count: usize = dirs.iter().map(|d| d.files.len()).sum();
        self.send(&["browse", &proto::esc(&user), "begin"]);
        for dir in dirs.iter().take(MAX_BROWSE_DIRS) {
            let bytes: u64 = dir.files.iter().map(|f| f.size).sum();
            self.send(&[
                "bdir",
                &proto::esc(&user),
                &proto::esc(&dir.name),
                &dir.files.len().to_string(),
                &bytes.to_string(),
            ]);
        }
        self.send(&[
            "browse",
            &proto::esc(&user),
            "done",
            &dir_count.to_string(),
            &file_count.to_string(),
        ]);
        self.browse_cache = Some((user.clone(), dirs));
        self.folder_cache = None;
        log_event(&format!(
            "browse done user={user} dirs={dir_count} files={file_count}"
        ));
    }

    fn poll_folder(&mut self) {
        let Some(pending) = self.pending_folder.as_ref() else {
            return;
        };
        let user = pending.user.clone();
        let dir = pending.dir.clone();
        let ask = pending.ask;
        let deadline = pending.deadline;
        let Some(client) = self.client.clone() else {
            self.pending_folder = None;
            return;
        };
        if let Some(dirs) = client.take_folder_contents(&user, &dir) {
            self.pending_folder = None;
            self.finish_folder(user, dir, ask, dirs);
        } else if Instant::now() >= deadline {
            self.pending_folder = None;
            let note = format!("{user} did not answer the folder request");
            self.send(&[
                "folder",
                &proto::esc(&user),
                &proto::esc(&dir),
                "error",
                &proto::esc(&note),
            ]);
            self.send(&["log", &proto::esc(&note)]);
            log_event(&format!("folder timeout user={user} dir={dir}"));
        }
    }

    fn finish_folder(
        &mut self,
        user: String,
        requested: String,
        ask: FolderAsk,
        dirs: Vec<SharedDirectory>,
    ) {
        let Some(found) = find_directory(&dirs, &requested) else {
            let note = "That folder is empty or not shared";
            self.send(&[
                "folder",
                &proto::esc(&user),
                &proto::esc(&requested),
                "error",
                &proto::esc(note),
            ]);
            self.send(&["log", note]);
            return;
        };
        let data = FolderData {
            user: user.clone(),
            requested: requested.clone(),
            actual: found.name.clone(),
            files: found.files.clone(),
        };
        self.folder_cache = Some(FolderData {
            user: data.user.clone(),
            requested: data.requested.clone(),
            actual: data.actual.clone(),
            files: data.files.clone(),
        });
        match ask {
            FolderAsk::View => self.send_folder(&data),
            FolderAsk::Download => self.queue_folder(&data),
        }
    }

    fn poll(&mut self) {
        self.poll_login();
        if self.client.is_none()
            && self.login_rx.is_none()
            && self.auto_reconnect
            && let Some(at) = self.reconnect_at
            && Instant::now() >= at
        {
            if !self.login_user.is_empty() && !self.login_pass.is_empty() {
                let user = self.login_user.clone();
                let pass = self.login_pass.clone();
                self.start_login_inner(user, pass, true);
            } else {
                self.auto_reconnect = false;
                self.reconnect_at = None;
                self.send(&["state", "offline", "No saved login"]);
            }
        }
        while let Ok((query, error)) = self.done_rx.try_recv() {
            if self.search.as_ref().is_some_and(|s| s.query == query) {
                if let Some(error) = error {
                    self.send(&["log", &proto::esc(&format!("Search: {error}"))]);
                }
                self.finish_search();
            }
        }
        if self.last_poll.elapsed() < POLL {
            return;
        }
        self.last_poll = Instant::now();
        let Some(client) = self.client.clone() else {
            return;
        };
        if let Some(loss) = client.session_loss() {
            self.session_lost(loss);
            return;
        }
        self.poll_hits();
        self.poll_browse();
        self.poll_folder();
        self.poll_downloads(&client);
        if self.ping_soon || self.last_ping.elapsed() >= PING {
            self.ping_soon = false;
            self.last_ping = Instant::now();
            match client.ping_server() {
                Ok(()) => log_event("ping ok"),
                Err(e) => {
                    // Do not tear down a live session over one failed send:
                    // the library reports a real loss through session_loss().
                    log_event(&format!("ping failed: {e}"));
                    if let Some(loss) = client.session_loss() {
                        self.session_lost(loss);
                    }
                }
            }
        }
    }

    fn session_lost(&mut self, loss: SessionLoss) {
        let reason = loss.to_string();
        log_event(&format!("session lost: {reason}"));
        let displaced = matches!(loss, SessionLoss::Displaced);
        let can_reconnect =
            !displaced && !self.login_user.is_empty() && !self.login_pass.is_empty();
        if !can_reconnect {
            self.send(&["dls_clear"]);
        }
        self.reset_session();
        if !can_reconnect {
            self.auto_reconnect = false;
            self.reconnect_at = None;
            self.send(&["state", "offline", &proto::esc(&reason)]);
            return;
        }
        self.auto_reconnect = true;
        self.schedule_reconnect(&reason);
    }

    fn poll_downloads(&mut self, client: &Client) {
        let downloads = client.get_all_downloads();
        let mut seen = HashSet::new();
        for d in &downloads {
            seen.insert(d.token);
            let (state, bytes, total, speed, note) = describe(&d.status, d.size, d.queue_position);
            if matches!(state, "done" | "cancelled" | "failed" | "timeout") {
                // History does not need to be queued again after a
                // reconnect. A failure is the user's call to retry.
                self.forget_wanted(&d.username, &d.filename);
            } else if let Some(w) = self
                .wanted
                .iter_mut()
                .find(|w| w.user == d.username && w.path == d.filename)
                && w.size != d.size
            {
                w.size = d.size;
                self.queue_dirty = true;
            }
            let signature = format!("{state}|{bytes}|{total}|{speed}|{note}");
            if self.dl_sig.get(&d.token) == Some(&signature) {
                continue;
            }
            let same_state = self
                .dl_sig
                .get(&d.token)
                .is_some_and(|old| old.split('|').next() == Some(state));
            let terminal = matches!(state, "done" | "cancelled" | "failed" | "timeout");
            let due = self
                .dl_sent_at
                .get(&d.token)
                .is_none_or(|at| at.elapsed() >= DL_UPDATE);
            if same_state && !terminal && !due {
                continue;
            }
            self.dl_sig.insert(d.token, signature);
            self.dl_sent_at.insert(d.token, Instant::now());
            self.send(&[
                "dl",
                &d.token.to_string(),
                &proto::esc(&d.username),
                &proto::esc(&d.filename),
                state,
                &bytes.to_string(),
                &total.to_string(),
                &speed.to_string(),
                &proto::esc(&note),
            ]);
        }
        let gone: Vec<u32> = self
            .dl_sig
            .keys()
            .filter(|token| !seen.contains(token))
            .copied()
            .collect();
        for token in gone {
            self.dl_sig.remove(&token);
            self.dl_sent_at.remove(&token);
            self.send(&["dl_remove", &token.to_string()]);
        }
    }
}

fn describe(
    status: &DownloadStatus,
    size: u64,
    queue: Option<u32>,
) -> (&'static str, u64, u64, u64, String) {
    match status {
        DownloadStatus::Queued => (
            "queued",
            0,
            size,
            0,
            queue.map(|q| format!("queue {q}")).unwrap_or_default(),
        ),
        DownloadStatus::InProgress {
            bytes_downloaded,
            total_bytes,
            speed_bytes_per_sec,
        } => (
            "active",
            *bytes_downloaded,
            *total_bytes,
            *speed_bytes_per_sec as u64,
            String::new(),
        ),
        DownloadStatus::Paused {
            bytes_downloaded,
            total_bytes,
        } => ("paused", *bytes_downloaded, *total_bytes, 0, String::new()),
        DownloadStatus::Completed => ("done", size, size, 0, String::new()),
        DownloadStatus::Cancelled => ("cancelled", 0, size, 0, String::new()),
        DownloadStatus::Failed(reason) => {
            ("failed", 0, size, 0, reason.clone().unwrap_or_default())
        }
        DownloadStatus::TimedOut => ("timeout", 0, size, 0, String::new()),
    }
}

fn basename(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .find(|p| !p.is_empty())
        .unwrap_or(path)
        .to_string()
}

/// Joins a shared folder and a file name with the separator the folder
/// already uses. Soulseek paths are backslash-first, but some peers send
/// forward slashes.
fn join_remote(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        return name.to_string();
    }
    if dir.ends_with(['\\', '/']) {
        return format!("{dir}{name}");
    }
    let sep = if dir.contains('\\') {
        '\\'
    } else if dir.contains('/') {
        '/'
    } else {
        '\\'
    };
    format!("{dir}{sep}{name}")
}

/// Compares remote folders for navigation only: separators and case are not
/// meaningful when the peer spells the same folder differently.
fn same_dir(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> String {
        s.replace('/', "\\").trim_end_matches('\\').to_lowercase()
    }
    norm(a) == norm(b)
}

fn find_directory<'a>(dirs: &'a [SharedDirectory], wanted: &str) -> Option<&'a SharedDirectory> {
    dirs.iter()
        .find(|d| same_dir(&d.name, wanted))
        .or_else(|| (dirs.len() == 1).then(|| &dirs[0]))
}

/// The local folder a folder download creates inside the download directory:
/// the remote folder's own name. `@@user\Music\Album` becomes `Album`, so the
/// files sit together in a folder of their own rather than loose in the
/// download directory. Empty, `.` and `..` pieces are ignored; a share root
/// has no name and stays the download directory itself.
fn local_folder(download_dir: &Path, remote_dir: &str) -> PathBuf {
    download_dir.join(local_subdir(remote_dir))
}

fn local_subdir(remote_dir: &str) -> PathBuf {
    let name = remote_dir
        .split(['\\', '/'])
        .rfind(|part| !part.is_empty() && *part != "." && *part != "..")
        .unwrap_or("");
    if name.is_empty() || name.starts_with("@@") {
        return PathBuf::new();
    }
    let clean: String = name.chars().filter(|c| !c.is_control()).collect();
    if clean.is_empty() || clean == "." || clean == ".." {
        return PathBuf::new();
    }
    PathBuf::from(clean)
}

/// How many files a search has collected, without cloning them.
fn search_total(client: &Client, query: &str) -> usize {
    client
        .search_file_counts()
        .into_iter()
        .find(|(q, _)| q == query)
        .map_or(0, |(_, n)| n)
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.client = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_saved_queue_round_trips_odd_names_and_folders() {
        let wanted = vec![
            Wanted {
                user: "a\tuser".into(),
                path: "@@abc\\Music\\Song\t100%.flac".into(),
                size: 48_200_000,
                dir: PathBuf::from("/home/you/Downloads/Soulseek/Selected Ambient"),
            },
            Wanted {
                user: "other".into(),
                path: "Music/Thing.mp3".into(),
                size: 8_900_000,
                dir: PathBuf::from("/tmp"),
            },
        ];
        let text = encode_queue("me\t100%", &wanted);
        let (owner, got) = decode_queue(&text);
        assert_eq!(owner, "me\t100%");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].user, wanted[0].user);
        assert_eq!(got[0].path, wanted[0].path);
        assert_eq!((got[0].size, &got[0].dir), (wanted[0].size, &wanted[0].dir));
        assert_eq!(
            (got[1].user.as_str(), got[1].path.as_str()),
            ("other", "Music/Thing.mp3")
        );
    }

    #[test]
    fn a_damaged_queue_line_is_skipped() {
        let (owner, got) = decode_queue(
            "owner\tme\nfile\tu\tp\tnotanumber\t/tmp\nfile\t\tp\t1\t/tmp\nfile\tu\tp\t12\t/tmp\n",
        );
        assert_eq!(owner, "me");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, "p");
        assert_eq!(got[0].size, 12);
    }

    #[test]
    fn a_finished_transfer_reads_as_done() {
        let (state, bytes, total, _, _) = describe(&DownloadStatus::Completed, 12, None);
        assert_eq!(state, "done");
        assert_eq!((bytes, total), (12, 12));
    }

    #[test]
    fn a_failure_keeps_its_reason() {
        let (state, _, _, _, note) = describe(
            &DownloadStatus::Failed(Some("peer is offline".into())),
            8,
            None,
        );
        assert_eq!(state, "failed");
        assert_eq!(note, "peer is offline");
    }

    #[test]
    fn a_queue_place_is_a_note() {
        let (state, _, _, _, note) = describe(&DownloadStatus::Queued, 8, Some(4));
        assert_eq!(state, "queued");
        assert_eq!(note, "queue 4");
    }

    #[test]
    fn a_remote_path_loses_its_folders() {
        assert_eq!(basename("@@abc\\Music\\Song.flac"), "Song.flac");
        assert_eq!(basename("Music/Song.mp3"), "Song.mp3");
    }

    #[test]
    fn a_folder_keeps_its_own_name_below_the_download_directory() {
        assert_eq!(
            local_subdir("@@abc\\Music\\Selected Ambient Works").to_string_lossy(),
            "Selected Ambient Works"
        );
        assert_eq!(local_subdir("@@abc").to_string_lossy(), "");
        assert_eq!(local_subdir("Music/Album").to_string_lossy(), "Album");
        assert_eq!(
            local_subdir("@@abc\\..\\Music\\\\Album\\").to_string_lossy(),
            "Album"
        );
        assert_eq!(local_subdir("@@abc\\..").to_string_lossy(), "");
    }

    #[test]
    fn a_folder_download_lands_in_its_own_folder_below_the_download_directory() {
        assert_eq!(
            local_folder(
                Path::new("/home/you/Downloads/Soulseek"),
                "@@abc\\Music\\Selected Ambient Works"
            ),
            PathBuf::from("/home/you/Downloads/Soulseek/Selected Ambient Works")
        );
    }

    #[test]
    fn a_folder_and_a_file_keep_their_separator() {
        assert_eq!(
            join_remote("@@abc\\Music", "Song.flac"),
            "@@abc\\Music\\Song.flac"
        );
        assert_eq!(
            join_remote("Music/Album", "Song.flac"),
            "Music/Album/Song.flac"
        );
        assert_eq!(
            join_remote("Music/Album/", "Song.flac"),
            "Music/Album/Song.flac"
        );
        assert_eq!(join_remote("", "Song.flac"), "Song.flac");
    }
}
