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
use soulseek_rs::{CancelHandle, Client, ClientSettings};
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

/// How long a search listens before it stops collecting, as the reference
/// client does. Results stream to the app while it runs.
const SEARCH_WINDOW: Duration = Duration::from_secs(10);
/// The helper's loop: read commands, poll state, flush events.
/// How often the client's accumulated state is read while online.
const POLL: Duration = Duration::from_millis(250);
/// The app keeps a bounded shortlist; sending more only walks memory.
const MAX_HITS: usize = 500;

fn main() {
    let Some(fd) = link_fd() else {
        eprintln!("cpz-soulseekd: CPZ_LINK_FD is not set");
        return;
    };
    // The app is our reason to exist: if it dies, go with it.
    #[cfg(target_os = "linux")]
    // SAFETY: prctl with PR_SET_PDEATHSIG is a plain syscall on this process.
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
    }

    let (done_tx, done_rx) = mpsc::channel();
    let mut helper = Helper {
        fd,
        out: VecDeque::new(),
        client: None,
        download_dir: default_download_dir(),
        login_rx: None,
        login_cancel: None,
        login_user: String::new(),
        search: None,
        pending: None,
        done_tx,
        done_rx,
        sent_hits: HashSet::new(),
        dl_sig: HashMap::new(),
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
        helper.flush();
        helper.wait();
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

struct SearchRun {
    query: String,
    cancel: Arc<AtomicBool>,
    sent: usize,
    total: usize,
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
    search: Option<SearchRun>,
    /// A search asked for while another was still winding down.
    pending: Option<String>,
    done_tx: Sender<(String, Option<String>)>,
    done_rx: Receiver<(String, Option<String>)>,
    sent_hits: HashSet<(String, String, u64)>,
    dl_sig: HashMap<u32, String>,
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
            "download" => {
                let user = m.get(1).map(|s| proto::unesc(s)).unwrap_or_default();
                let path = m.get(2).map(|s| proto::unesc(s)).unwrap_or_default();
                let size = m.get(3).and_then(|v| v.parse().ok()).unwrap_or(0);
                self.download(user, path, size);
            }
            "cancel" => {
                let user = m.get(1).map(|s| proto::unesc(s)).unwrap_or_default();
                let path = m.get(2).map(|s| proto::unesc(s)).unwrap_or_default();
                self.cancel(user, path);
            }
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
        self.reset_session();
        self.send(&["dls_clear"]);
        self.send(&["state", "connecting", ""]);
        self.flush();
        let settings = ClientSettings {
            enable_listen: false,
            shared_directories: Vec::new(),
            ..ClientSettings::new(user.clone(), pass)
        };
        let client = Client::with_settings(settings);
        let cancel = client.cancel_handle();
        let (tx, rx) = mpsc::channel();
        self.login_rx = Some(rx);
        self.login_cancel = Some(cancel);
        self.login_user = user;
        thread::spawn(move || {
            let mut client = client;
            let result = client.connect().and_then(|()| client.login());
            match result {
                Ok(true) => {
                    let _ = tx.send(Ok(client));
                }
                Ok(false) => {
                    let _ = tx.send(Err("The server rejected the login".into()));
                }
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                }
            }
        });
    }

    fn cancel_login(&mut self) {
        self.reset_session();
    }

    fn poll_login(&mut self) {
        let Some(rx) = &self.login_rx else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                self.reset_session();
                self.send(&["state", "offline", "The login helper stopped"]);
                return;
            }
        };
        self.login_rx = None;
        self.login_cancel = None;
        match result {
            Ok(client) => {
                let _ = std::fs::create_dir_all(&self.download_dir);
                self.client = Some(Arc::new(client));
                let user = std::mem::take(&mut self.login_user);
                self.send(&["state", "online", &proto::esc(&user)]);
            }
            Err(e) => {
                self.login_user.clear();
                self.send(&["state", "offline", &proto::esc(&e)]);
            }
        }
    }

    fn logout(&mut self) {
        self.reset_session();
        self.send(&["dls_clear"]);
        self.send(&["state", "offline", ""]);
    }

    /// Drops the client and everything tied to its session, without
    /// telling the app. A search thread still holding an Arc sees the
    /// cancel flag and lets go within its 100 ms poll; the Client drops
    /// and disconnects then.
    fn reset_session(&mut self) {
        if let Some(cancel) = self.login_cancel.take() {
            cancel.cancel();
        }
        self.login_rx = None;
        self.login_user.clear();
        if let Some(s) = &self.search {
            s.cancel.store(true, Ordering::Relaxed);
        }
        self.search = None;
        self.pending = None;
        self.sent_hits.clear();
        self.dl_sig.clear();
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

    fn download(&mut self, user: String, path: String, size: u64) {
        let Some(client) = self.client.clone() else {
            self.send(&["log", "Not connected"]);
            return;
        };
        let _ = std::fs::create_dir_all(&self.download_dir);
        // A retry after a failure replaces the dead row rather than stacking
        // a second one beside it.
        for d in client.get_all_downloads() {
            if d.username == user && d.filename == path && d.is_finished() {
                let _ = client.remove_download(&d.username, &d.filename);
            }
        }
        let dir = self.download_dir.to_string_lossy().into_owned();
        match client.download(path.clone(), user, size, dir) {
            Ok(_) => {
                let name = basename(&path);
                self.send(&["log", &proto::esc(&format!("Queued {name}"))]);
            }
            Err(e) => {
                self.send(&["log", &proto::esc(&format!("Could not queue: {e}"))]);
            }
        }
    }

    fn cancel(&mut self, user: String, path: String) {
        let Some(client) = &self.client else {
            return;
        };
        if client.cancel_download(&user, &path) {
            self.send(&["log", "Transfer cancelled"]);
        }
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

    fn poll(&mut self) {
        self.poll_login();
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
        self.poll_downloads(&client);
    }

    fn session_lost(&mut self, loss: SessionLoss) {
        self.send(&["state", "offline", &proto::esc(&loss.to_string())]);
        self.reset_session();
        self.send(&["dls_clear"]);
    }

    fn poll_downloads(&mut self, client: &Client) {
        let downloads = client.get_all_downloads();
        let mut seen = HashSet::new();
        for d in &downloads {
            seen.insert(d.token);
            let (state, bytes, total, speed, note) = describe(&d.status, d.size, d.queue_position);
            let signature = format!("{state}|{bytes}|{total}|{speed}|{note}");
            if self.dl_sig.get(&d.token) == Some(&signature) {
                continue;
            }
            self.dl_sig.insert(d.token, signature);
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
}
