//! A Soulseek client for the M5Stack CardputerZero, on Gh0st SDK v1.
//!
//! The app draws the pages and takes the keys. The Soulseek protocol lives
//! in `cpz-soulseekd`, a helper this app starts through the SDK's sidecar
//! API: the SDK asks an app to start no threads and keep no idle timers, so
//! the blocking network library and its threads stay out of the UI process.
//!
//! Run it on a PC with `--sim`, keys from stdin:
//!
//!     printf 'wait 100\ndown\n' | ./target/debug/cpz-soulseek --sim frames

use cpz_soulseek_proto as proto;
use gh0st_app::Post;
use gh0st_app::frames::Ring;
use gh0st_app::prelude::*;
use gh0st_app::secret::{Keyring, Lookup};
use gh0st_app::sidecar::{Env, Sidecar};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const KEY_USER: &str = "soulseek.username";
const KEY_DIR: &str = "soulseek.download_dir";
const KEY_HISTORY: &str = "soulseek.search_history";
const KEYRING_SERVICE: &str = "cpz-soulseek";

// Menu commands. Ids stay below 0xffff_fff0, as the SDK asks.
const CONNECT: u32 = 1;
const ACCOUNT: u32 = 2;
const FIND: u32 = 3;
const DOWNLOADS: u32 = 4;
const AGAIN: u32 = 5;
const STOP: u32 = 6;
const CLEAR_RESULTS: u32 = 7;
const CLEAR_FINISHED: u32 = 8;
const CANCEL: u32 = 9;
const LOGOUT: u32 = 10;
const FOLDER: u32 = 11;
const STOP_CONNECT: u32 = 12;
const OPEN_FOLDER: u32 = 13;
const GET_FOLDER: u32 = 14;
const BROWSE_USER: u32 = 15;
const DOWNLOAD_FILE: u32 = 16;
const CANCEL_ALL: u32 = 17;
const REMOVE_HISTORY: u32 = 18;
const CLEAR_HISTORY: u32 = 19;
const CANCEL_DIALOG: u32 = 20;
const FOLDER_DIALOG: u32 = 21;
const CANCEL_ALL_DIALOG: u32 = 22;

const MAX_RESULTS: usize = 500;
const MAX_HISTORY: usize = 20;

/// The sidecar's two fd names. The ring is unused but the SDK's sidecar
/// hands one to every helper; one pixel of it is enough.
const ENV: Env = Env {
    link: "CPZ_LINK_FD",
    ring: "CPZ_RING_FD",
};

fn main() {
    gh0st_app::run(App::new());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Login,
    Offline,
    Connecting,
    Online,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Search,
    Downloads,
    Folder,
    User,
    History,
}

struct Hit {
    label: String,
    note: String,
    right: String,
    user: String,
    path: String,
    size: u64,
    bitrate: u32,
    slots: u8,
    speed: u32,
}

struct FolderFile {
    label: String,
    note: String,
    right: String,
    name: String,
    size: u64,
    bitrate: u32,
    duration: u32,
}

struct FolderPage {
    user: String,
    dir: String,
    title: String,
    context: String,
    files: Vec<FolderFile>,
    total: usize,
    loading: bool,
    list: List,
    from_user: bool,
}

struct DirView {
    label: String,
    note: String,
    right: String,
    name: String,
}

struct UserPage {
    user: String,
    title: String,
    context: String,
    dirs: Vec<DirView>,
    loading: bool,
    list: List,
}

struct DlView {
    token: u32,
    label: String,
    meta: String,
    tag: String,
    tone: Tone,
    state: String,
    user: String,
    path: String,
    bytes: u64,
    total: u64,
    speed: u64,
    note: String,
}

struct App {
    form: Form,
    username: String,
    password: String,
    mode: Mode,
    /// A session loss the helper is recovering from, not a login the user
    /// started. The page keeps the search it had.
    reconnecting: bool,
    error: String,
    view: View,
    query: TextField,
    editing: bool,
    results: Vec<Hit>,
    seen: HashSet<(String, String, u64)>,
    list: List,
    search_query: String,
    search_context: String,
    search_count: String,
    searching: bool,
    found: usize,
    folder: Option<FolderPage>,
    user_page: Option<UserPage>,
    history: Vec<String>,
    history_list: List,
    history_context: String,
    history_back_editing: bool,
    downloads: HashMap<u32, DlView>,
    order: Vec<u32>,
    dl_list: List,
    downloads_back: Option<(View, bool)>,
    downloads_context: String,
    side: Option<Sidecar>,
    watch: Option<Watch>,
    download_dir: PathBuf,
    pending_cancel: Option<u32>,
    stopping: bool,
    helper_restarts: u8,
    last_helper_exit: Option<Instant>,
}

impl App {
    fn new() -> App {
        App {
            form: Form::new(),
            username: String::new(),
            password: String::new(),
            mode: Mode::Login,
            reconnecting: false,
            error: String::new(),
            view: View::Search,
            query: TextField::new(),
            editing: true,
            results: Vec::new(),
            seen: HashSet::new(),
            list: List::stopping(),
            search_query: String::new(),
            search_context: String::new(),
            search_count: String::new(),
            searching: false,
            found: 0,
            folder: None,
            user_page: None,
            history: Vec::new(),
            history_list: List::stopping(),
            history_context: String::new(),
            history_back_editing: false,
            downloads: HashMap::new(),
            order: Vec::new(),
            dl_list: List::stopping(),
            downloads_back: None,
            downloads_context: String::new(),
            side: None,
            watch: None,
            download_dir: PathBuf::new(),
            pending_cancel: None,
            stopping: false,
            helper_restarts: 0,
            last_helper_exit: None,
        }
    }

    fn keyring_attrs(user: &str) -> [(&str, &str); 2] {
        [("service", KEYRING_SERVICE), ("user", user)]
    }

    /// The helper is a second program shipped beside this one. An env
    /// override makes a test or a dev build able to point elsewhere.
    fn helper_path() -> String {
        if let Ok(path) = std::env::var("CPZ_SOULSEEK_HELPER") {
            return path;
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let beside = dir.join("cpz-soulseekd");
            if beside.exists() {
                return beside.to_string_lossy().into_owned();
            }
        }
        "/usr/share/APPLaunch/bin/cpz-soulseekd".into()
    }

    fn ensure_helper(&mut self, cx: &mut Cx) -> bool {
        if let Some(side) = &self.side {
            if !side.closed() {
                return true;
            }
            if let Some(watch) = self.watch.take() {
                cx.unwatch(watch);
            }
            self.side = None;
        }
        let ring = match Ring::create(c"cpz-soulseek", 1, 1) {
            Ok(ring) => ring,
            Err(e) => {
                self.error = format!("No sidecar ring: {e}");
                return false;
            }
        };
        match Sidecar::spawn(&[Self::helper_path()], ENV, ring) {
            Ok(side) => {
                self.watch = Some(cx.watch(side.fd()));
                if let Some(pid) = side.pid {
                    cx.adopt(pid);
                }
                self.side = Some(side);
                true
            }
            Err(e) => {
                self.error = format!("No network helper: {e}");
                false
            }
        }
    }

    fn send(&mut self, fields: &[&str]) -> bool {
        self.side.as_ref().is_some_and(|side| side.send(fields))
    }

    fn open_login(&mut self, cx: &mut Cx) {
        self.form = Form::new()
            .text("Username")
            .with(&self.username)
            .placeholder("your Soulseek login")
            .password("Password")
            .with(&self.password)
            .placeholder("your password");
        self.form.clear_errors();
        self.error.clear();
        self.mode = Mode::Login;
        let _ = cx;
    }

    fn submit_login(&mut self, cx: &mut Cx) {
        let user = self.form.value(0).trim().to_string();
        let pass = self.form.value(1).to_string();
        if user.is_empty() {
            self.form.error(0, "Needed");
            return;
        }
        if user.len() > 64 {
            self.form.error(0, "Too long");
            return;
        }
        if pass.is_empty() {
            self.form.error(1, "Needed");
            return;
        }
        if pass.len() > 200 {
            self.form.error(1, "Too long");
            return;
        }
        if user != self.username {
            // Results belong to the account they came from.
            self.clear_results();
            self.query = TextField::new();
        }
        self.username = user;
        self.set_password(pass);
        self.connect(cx);
    }

    fn set_password(&mut self, mut next: String) {
        wipe(&mut self.password);
        self.password = std::mem::take(&mut next);
    }

    fn send_session(&mut self) -> bool {
        let dir = self.download_dir.to_string_lossy().into_owned();
        let told_dir = self.send(&["dir", &proto::esc(&dir)]);
        let told_login = self.send(&[
            "login",
            &proto::esc(&self.username),
            &proto::esc(&self.password),
        ]);
        told_dir && told_login
    }

    fn connect(&mut self, cx: &mut Cx) {
        if self.username.is_empty() || self.password.is_empty() {
            self.open_login(cx);
            return;
        }
        if !self.ensure_helper(cx) {
            self.mode = Mode::Offline;
            return;
        }
        self.error.clear();
        self.mode = Mode::Connecting;
        self.reconnecting = false;
        self.stopping = false;
        self.helper_restarts = 0;
        self.last_helper_exit = None;
        self.view = View::Search;
        self.searching = false;
        if !self.send_session() {
            self.mode = Mode::Offline;
            self.error = "The network helper is not running".into();
            if let Some(watch) = self.watch.take() {
                cx.unwatch(watch);
            }
            self.side = None;
        }
    }

    fn logout(&mut self, cx: &mut Cx) {
        self.send(&["logout"]);
        self.mode = Mode::Offline;
        self.reconnecting = false;
        self.searching = false;
        self.clear_downloads();
        self.clear_results();
        self.folder = None;
        self.user_page = None;
        self.downloads_back = None;
        self.view = View::Search;
        self.query = TextField::new();
        let _ = cx;
    }

    fn start_search(&mut self, cx: &mut Cx) {
        let query = self.query.text().trim().to_string();
        if query.is_empty() {
            cx.toast("Type something to search for");
            self.editing = true;
            return;
        }
        if query.len() > 120 {
            cx.toast("Keep the query under 120 bytes");
            return;
        }
        if self.searching {
            cx.toast("A search is already running");
            return;
        }
        self.editing = false;
        self.view = View::Search;
        self.results.clear();
        self.seen.clear();
        self.found = 0;
        self.list.select(0);
        self.search_query.clone_from(&query);
        self.refresh_search_context();
        if !self.send(&["search", &proto::esc(&query)]) {
            self.editing = true;
            self.search_query.clear();
            self.search_context.clear();
            self.search_count.clear();
            cx.toast("Not connected");
        } else {
            self.remember_query(&query, cx);
        }
    }

    fn clear_results(&mut self) {
        if self.searching {
            self.send(&["cancel_search"]);
        }
        self.searching = false;
        self.results.clear();
        self.seen.clear();
        self.found = 0;
        self.search_query.clear();
        self.search_context.clear();
        self.search_count.clear();
        self.list.select(0);
    }

    fn refresh_search_context(&mut self) {
        let shown = self.results.len();
        let total = self.found.max(shown);
        self.search_context.clear();
        self.search_count.clear();
        if self.search_query.is_empty() {
            return;
        }
        let mut query: String = self.search_query.chars().take(8).collect();
        if self.search_query.chars().count() > 8 {
            query.push_str("...");
        }
        self.search_context = query;
        self.search_count = if total == 1 {
            "1 hit".into()
        } else {
            format!("{total} hits")
        };
    }

    fn save_history(&mut self, cx: &mut Cx) {
        cx.settings()
            .set_str(KEY_HISTORY, &encode_history(&self.history));
        self.history_context = if self.history.is_empty() {
            "empty".into()
        } else {
            format!("{} saved", self.history.len())
        };
    }

    fn remember_query(&mut self, query: &str, cx: &mut Cx) {
        let query = query.trim();
        if query.is_empty() {
            return;
        }
        self.history.retain(|old| !old.eq_ignore_ascii_case(query));
        self.history.insert(0, query.to_string());
        self.history.truncate(MAX_HISTORY);
        self.history_list.set_len(self.history.len());
        self.save_history(cx);
    }

    fn open_history(&mut self) {
        self.history_back_editing = self.editing;
        self.view = View::History;
        self.editing = false;
        self.history_list.select(0);
        self.history_list.set_len(self.history.len());
    }

    fn repeat_history(&mut self, cx: &mut Cx) {
        let Some(query) = self.history.get(self.history_list.selected()).cloned() else {
            return;
        };
        if self.searching {
            cx.toast("A search is already running");
            return;
        }
        self.query.set(&query);
        self.view = View::Search;
        self.editing = false;
        self.start_search(cx);
    }

    fn remove_history(&mut self, cx: &mut Cx) {
        let index = self.history_list.selected();
        if index >= self.history.len() {
            return;
        }
        self.history.remove(index);
        self.history_list.set_len(self.history.len());
        self.save_history(cx);
    }

    fn clear_history(&mut self, cx: &mut Cx) {
        self.history.clear();
        self.history_list.select(0);
        self.history_list.set_len(0);
        self.save_history(cx);
    }

    fn clear_downloads(&mut self) {
        self.downloads.clear();
        self.order.clear();
        self.dl_list.select(0);
        self.refresh_download_context();
    }

    fn refresh_download_context(&mut self) {
        let total = self.order.len();
        let active = self
            .downloads
            .values()
            .filter(|d| !is_terminal(&d.state))
            .count();
        self.downloads_context = if total == 0 {
            String::new()
        } else if active == 0 {
            format!("{total} finished")
        } else {
            format!("{active} active")
        };
    }

    fn selected_hit(&self) -> Option<&Hit> {
        self.results.get(self.list.selected())
    }

    fn open_selected_folder(&mut self, cx: &mut Cx) {
        let Some(hit) = self.selected_hit() else {
            return;
        };
        let user = hit.user.clone();
        let dir = parent_dir(&hit.path).to_string();
        if dir.is_empty() {
            cx.toast("That file is at the top of the share");
            return;
        }
        let files: Vec<FolderFile> = self
            .results
            .iter()
            .filter(|h| h.user == user && same_dir(parent_dir(&h.path), &dir))
            .map(|h| FolderFile {
                label: basename(&h.path),
                note: quality_note(h.bitrate, 0),
                right: h.right.clone(),
                name: basename(&h.path),
                size: h.size,
                bitrate: h.bitrate,
                duration: 0,
            })
            .collect();
        self.begin_folder(user.clone(), dir.clone(), files, false);
        if !self.send(&["folder", &proto::esc(&user), &proto::esc(&dir)]) {
            cx.toast("Not connected");
        }
    }

    fn open_user_folder(&mut self, cx: &mut Cx) {
        let Some(page) = &self.user_page else {
            return;
        };
        let Some(dir) = page.dirs.get(page.list.selected()) else {
            return;
        };
        let user = page.user.clone();
        let name = dir.name.clone();
        self.begin_folder(user.clone(), name.clone(), Vec::new(), true);
        if !self.send(&["folder", &proto::esc(&user), &proto::esc(&name)]) {
            cx.toast("Not connected");
        }
    }

    fn begin_folder(&mut self, user: String, dir: String, files: Vec<FolderFile>, from_user: bool) {
        let total = files.len();
        let title = basename(&dir);
        let context = folder_context(&user, total);
        let mut list = List::stopping();
        list.set_len(files.len());
        self.folder = Some(FolderPage {
            user,
            dir,
            title,
            context,
            files,
            total,
            loading: true,
            list,
            from_user,
        });
        self.view = View::Folder;
        self.editing = false;
    }

    fn browse_selected_user(&mut self, cx: &mut Cx) {
        let user = match self.view {
            View::Search => self.selected_hit().map(|h| h.user.clone()),
            View::Folder => self.folder.as_ref().map(|f| f.user.clone()),
            View::User => self.user_page.as_ref().map(|u| u.user.clone()),
            View::Downloads | View::History => None,
        }
        .unwrap_or_default();
        if user.is_empty() {
            return;
        }
        let dirs = self.search_dirs_for(&user);
        let context = format!("{} folders", dirs.len());
        let mut list = List::stopping();
        list.set_len(dirs.len());
        self.user_page = Some(UserPage {
            user: user.clone(),
            title: user.clone(),
            context,
            dirs,
            loading: true,
            list,
        });
        self.view = View::User;
        self.editing = false;
        if !self.send(&["browse", &proto::esc(&user)]) {
            cx.toast("Not connected");
        }
    }

    /// Folders that the current search already knows for `user`, shown while
    /// the full share is on its way.
    fn search_dirs_for(&self, user: &str) -> Vec<DirView> {
        let mut seen: HashMap<String, (usize, u64)> = HashMap::new();
        for hit in &self.results {
            if hit.user != user {
                continue;
            }
            let dir = parent_dir(&hit.path).to_string();
            if dir.is_empty() {
                continue;
            }
            let entry = seen.entry(dir).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += hit.size;
        }
        let mut dirs: Vec<DirView> = seen
            .into_iter()
            .map(|(name, (files, bytes))| DirView {
                label: basename(&name),
                note: display_dir(&name),
                right: format!("{files} · {}", human_size(bytes)),
                name,
            })
            .collect();
        dirs.sort_by_key(|a| a.note.to_lowercase());
        dirs
    }

    /// The folder to act on: the selected hit's parent, the open folder, or
    /// the folder picked in the user's share.
    fn folder_target(&self) -> Option<(String, String)> {
        match self.view {
            View::Search => self
                .selected_hit()
                .map(|h| (h.user.clone(), parent_dir(&h.path).to_string())),
            View::Folder => self
                .folder
                .as_ref()
                .map(|f| (f.user.clone(), f.dir.clone())),
            View::User => self.user_page.as_ref().and_then(|u| {
                u.dirs
                    .get(u.list.selected())
                    .map(|d| (u.user.clone(), d.name.clone()))
            }),
            View::Downloads | View::History => None,
        }
        .filter(|(_, dir)| !dir.is_empty())
    }

    fn download_selected_folder(&mut self, cx: &mut Cx) {
        let Some((user, dir)) = self.folder_target() else {
            cx.toast("That file is at the top of the share");
            return;
        };
        if !self.send(&["download_dir", &proto::esc(&user), &proto::esc(&dir)]) {
            cx.toast("Not connected");
        } else if let Some(data) = self.folder.as_ref()
            && same_dir(&data.dir, &dir)
            && data.total > 0
        {
            cx.toast(&format!("Queuing {} files", data.total));
        } else {
            cx.toast("Reading folder…");
        }
    }

    fn queue_folder_file(&mut self, cx: &mut Cx) {
        let Some(page) = &self.folder else {
            return;
        };
        let Some(file) = page.files.get(page.list.selected()) else {
            return;
        };
        let user = page.user.clone();
        let dir = page.dir.clone();
        let name = file.name.clone();
        let label = file.label.clone();
        let size = file.size;
        let sent = self.send(&[
            "download_file",
            &proto::esc(&user),
            &proto::esc(&dir),
            &proto::esc(&name),
            &size.to_string(),
        ]);
        if sent {
            cx.toast(&format!("Queuing {label}"));
        } else {
            cx.toast("Not connected");
        }
    }

    fn queue_download(&mut self, index: usize, cx: &mut Cx) {
        let Some(hit) = self.results.get(index) else {
            return;
        };
        let user = hit.user.clone();
        let path = hit.path.clone();
        let size = hit.size;
        if !self.send(&[
            "download",
            &proto::esc(&user),
            &proto::esc(&path),
            &size.to_string(),
        ]) {
            cx.toast("Not connected");
        }
    }

    fn selected_download(&self) -> Option<&DlView> {
        let token = self.order.get(self.dl_list.selected())?;
        self.downloads.get(token)
    }

    /// Enter on a transfer: retry a failed one, do nothing to one that is
    /// running (Stop is the chip on 7 and Del), and say so for a finished
    /// one. Cancelling is never a stray Enter away.
    fn enter_transfer(&mut self, cx: &mut Cx) {
        let Some(dl) = self.selected_download() else {
            return;
        };
        let state = dl.state.clone();
        match state.as_str() {
            "failed" | "cancelled" | "timeout" => {
                let user = dl.user.clone();
                let path = dl.path.clone();
                let size = dl.total;
                if !self.send(&[
                    "download",
                    &proto::esc(&user),
                    &proto::esc(&path),
                    &size.to_string(),
                ]) {
                    cx.toast("Not connected");
                }
            }
            "done" => cx.toast("That transfer is finished"),
            _ => {}
        }
    }

    fn ask_cancel(&mut self, cx: &mut Cx) {
        let Some(dl) = self.selected_download() else {
            return;
        };
        if matches!(
            dl.state.as_str(),
            "done" | "cancelled" | "failed" | "timeout"
        ) {
            cx.toast("That transfer has finished");
            return;
        }
        let token = dl.token;
        let name = basename(&dl.path);
        self.pending_cancel = Some(token);
        cx.ask(
            CANCEL_DIALOG,
            Dialog::confirm("Stop transfer", &format!("{name} — delete its part?"))
                .yes("stop")
                .no("keep"),
        );
    }

    fn ask_cancel_all(&mut self, cx: &mut Cx) {
        let active = self
            .downloads
            .values()
            .filter(|d| !is_terminal(&d.state))
            .count();
        if active == 0 {
            cx.toast("Nothing is waiting");
            return;
        }
        let line = if active == 1 {
            "1 transfer — delete its part files?".to_string()
        } else {
            format!("{active} transfers — delete their part files?")
        };
        cx.ask(
            CANCEL_ALL_DIALOG,
            Dialog::confirm("Cancel all transfers", &line)
                .danger()
                .yes("stop")
                .no("keep"),
        );
    }

    fn show_folder_dialog(&mut self, cx: &mut Cx) {
        let dir = self.download_dir.to_string_lossy().into_owned();
        cx.ask(
            FOLDER_DIALOG,
            Dialog::text("Download location", "/home/you/Music")
                .value(&dir)
                .yes("save"),
        );
    }

    fn set_folder(&mut self, path: &str, cx: &mut Cx) {
        let path = path.trim();
        if path.is_empty() {
            return;
        }
        let dir = PathBuf::from(path);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            cx.toast_tone(Tone::Critical, &format!("No such folder: {e}"));
            return;
        }
        self.download_dir = dir;
        cx.settings().set_str(KEY_DIR, path);
        let dir = self.download_dir.to_string_lossy().into_owned();
        self.send(&["dir", &proto::esc(&dir)]);
    }

    /// Reads one helper event. Returns whether the frame changed.
    fn handle(&mut self, m: Vec<String>, cx: &mut Cx) -> bool {
        let Some(verb) = m.first().map(String::as_str) else {
            return false;
        };
        let field = |i: usize| m.get(i).cloned().unwrap_or_default();
        match verb {
            "state" => {
                let what = field(1);
                let detail = proto::unesc(&field(2));
                match what.as_str() {
                    "connecting" => {
                        self.mode = Mode::Connecting;
                        // Keep `reconnecting` if an automatic helper restart
                        // set it; a fresh Connect clears it before sending.
                    }
                    "reconnecting" => {
                        self.mode = Mode::Connecting;
                        self.reconnecting = true;
                        self.searching = false;
                        self.error = detail;
                        // Keep the page, search results, folders and transfer
                        // rows. A request that was in flight will not be
                        // answered by the old client, so stop its spinner.
                        if let Some(page) = self.folder.as_mut() {
                            page.loading = false;
                        }
                        if let Some(page) = self.user_page.as_mut() {
                            page.loading = false;
                        }
                    }
                    "online" => {
                        let was_reconnecting = self.reconnecting;
                        self.reconnecting = false;
                        self.mode = Mode::Online;
                        self.error.clear();
                        // Keep the results the user had. Only a fresh login
                        // starts on the search field; a reconnect returns to
                        // the list it lost.
                        self.editing = self.results.is_empty();
                        // The form's password copy is no longer needed; its
                        // Drop zeroes the fields.
                        self.form = Form::new();
                        cx.settings().set_str(KEY_USER, &self.username);
                        if was_reconnecting {
                            cx.toast_tone(Tone::Ok, "Reconnected");
                        } else {
                            let mut keyring = Keyring::connect();
                            let _ = keyring.store(
                                "Soulseek login",
                                &Self::keyring_attrs(&self.username),
                                self.password.as_bytes(),
                                true,
                            );
                            cx.toast_tone(Tone::Ok, &format!("Signed in as {}", self.username));
                        }
                    }
                    "offline" => {
                        let was_reconnecting = self.reconnecting;
                        let was_connecting = self.mode == Mode::Connecting && !was_reconnecting;
                        let was_online = self.mode == Mode::Online;
                        self.reconnecting = false;
                        self.mode = Mode::Offline;
                        self.searching = false;
                        self.clear_downloads();
                        self.folder = None;
                        self.user_page = None;
                        self.downloads_back = None;
                        self.view = View::Search;
                        if !detail.is_empty() {
                            self.error = detail.clone();
                            if (was_online || was_reconnecting) && !cx.in_front() {
                                cx.post_with(
                                    "session",
                                    "Soulseek disconnected",
                                    &detail,
                                    Post {
                                        tone: Tone::Warning,
                                        ..Post::default()
                                    },
                                );
                            } else {
                                cx.toast_tone(Tone::Warning, &detail);
                            }
                            if was_connecting {
                                // A refused login is the common case: clear
                                // the rejected password and ask again.
                                self.set_password(String::new());
                                self.open_login(cx);
                                self.error = detail;
                            }
                        }
                    }
                    _ => {}
                }
            }
            "search" => {
                let query = proto::unesc(&field(1));
                if query != self.search_query {
                    return false;
                }
                match field(2).as_str() {
                    "begin" => {
                        self.searching = true;
                        self.found = 0;
                        self.refresh_search_context();
                    }
                    "done" => {
                        self.searching = false;
                        self.found = field(3).parse().unwrap_or(self.results.len());
                        let found = self.found.max(self.results.len());
                        self.refresh_search_context();
                        if cx.in_front() {
                            if found == 0 {
                                cx.sound(Sound::Error);
                            }
                        } else {
                            let body = if found == 0 {
                                format!("No results for \"{query}\"")
                            } else {
                                format!("{found} results for \"{query}\"")
                            };
                            cx.post("search", "Search finished", &body);
                        }
                    }
                    _ => {}
                }
            }
            "hit" => {
                let query = proto::unesc(&field(1));
                if query != self.search_query {
                    return false;
                }
                let user = proto::unesc(&field(2));
                let size: u64 = field(3).parse().unwrap_or(0);
                let bitrate: u32 = field(4).parse().unwrap_or(0);
                let slots: u8 = field(5).parse().unwrap_or(0);
                let speed: u32 = field(6).parse().unwrap_or(0);
                let path = proto::unesc(&field(7));
                let key = (user.clone(), path.clone(), size);
                if !self.seen.insert(key) || self.results.len() >= MAX_RESULTS {
                    return false;
                }
                let right = human_size(size);
                self.results.push(Hit {
                    label: basename(&path),
                    note: search_note(&user, &path, bitrate, slots, speed),
                    right,
                    user,
                    path,
                    size,
                    bitrate,
                    slots,
                    speed,
                });
                self.list.set_len(self.results.len());
                self.found = self.found.max(self.results.len());
                self.refresh_search_context();
            }
            "browse" => {
                let user = proto::unesc(&field(1));
                let Some(page) = self.user_page.as_mut() else {
                    return false;
                };
                if page.user != user {
                    return false;
                }
                match field(2).as_str() {
                    "begin" => {
                        page.dirs.clear();
                        page.loading = true;
                        page.list.select(0);
                        page.list.set_len(0);
                        page.context = "…".into();
                        return true;
                    }
                    "done" => {
                        page.loading = false;
                        page.dirs.sort_by_key(|a| a.note.to_lowercase());
                        page.list.set_len(page.dirs.len());
                        page.context = format!("{} folders", page.dirs.len());
                        return true;
                    }
                    "error" => {
                        page.loading = false;
                        let reason = proto::unesc(&field(3));
                        page.context = format!("{} folders", page.dirs.len());
                        cx.toast_tone(
                            Tone::Warning,
                            if reason.is_empty() {
                                "Could not read that share"
                            } else {
                                &reason
                            },
                        );
                        return true;
                    }
                    _ => return false,
                }
            }
            "bdir" => {
                let user = proto::unesc(&field(1));
                let Some(page) = self.user_page.as_mut() else {
                    return false;
                };
                if page.user != user {
                    return false;
                }
                let name = proto::unesc(&field(2));
                let files: usize = field(3).parse().unwrap_or(0);
                let bytes: u64 = field(4).parse().unwrap_or(0);
                page.dirs.push(DirView {
                    label: basename(&name),
                    note: display_dir(&name),
                    right: format!("{files} · {}", human_size(bytes)),
                    name,
                });
                page.list.set_len(page.dirs.len());
                page.context = format!("{} folders", page.dirs.len());
                return true;
            }
            "folder" => {
                let user = proto::unesc(&field(1));
                let dir = proto::unesc(&field(2));
                let Some(page) = self.folder.as_mut() else {
                    return false;
                };
                if page.user != user {
                    return false;
                }
                match field(3).as_str() {
                    "begin" => {
                        let total: usize = field(4).parse().unwrap_or(0);
                        page.dir = dir.clone();
                        page.title = basename(&dir);
                        page.total = total;
                        page.files.clear();
                        page.loading = true;
                        page.list.select(0);
                        page.list.set_len(0);
                        page.context = folder_context(&user, total);
                        return true;
                    }
                    "done" => {
                        page.loading = false;
                        page.total = field(4)
                            .parse()
                            .unwrap_or(page.files.len())
                            .max(page.files.len());
                        page.context = folder_context(&user, page.total);
                        page.list.set_len(page.files.len());
                        return true;
                    }
                    "error" => {
                        page.loading = false;
                        let reason = proto::unesc(&field(4));
                        page.context = folder_context(&user, page.total);
                        cx.toast_tone(
                            Tone::Warning,
                            if reason.is_empty() {
                                "Could not read that folder"
                            } else {
                                &reason
                            },
                        );
                        return true;
                    }
                    _ => return false,
                }
            }
            "bfile" => {
                let user = proto::unesc(&field(1));
                let dir = proto::unesc(&field(2));
                let name = proto::unesc(&field(3));
                let Some(page) = self.folder.as_mut() else {
                    return false;
                };
                if page.user != user {
                    return false;
                }
                if !same_dir(&page.dir, &dir) {
                    page.dir = dir.clone();
                    page.title = basename(&dir);
                }
                let size: u64 = field(4).parse().unwrap_or(0);
                let bitrate: u32 = field(5).parse().unwrap_or(0);
                let duration: u32 = field(6).parse().unwrap_or(0);
                if page.files.iter().any(|f| f.name == name && f.size == size) {
                    return false;
                }
                page.files.push(FolderFile {
                    label: name.clone(),
                    note: quality_note(bitrate, duration),
                    right: human_size(size),
                    name,
                    size,
                    bitrate,
                    duration,
                });
                page.total = page.total.max(page.files.len());
                page.list.set_len(page.files.len());
                page.context = folder_context(&user, page.total);
                return true;
            }
            "dl" => {
                let Ok(token) = field(1).parse::<u32>() else {
                    return false;
                };
                let user = proto::unesc(&field(2));
                let path = proto::unesc(&field(3));
                let state = field(4);
                let bytes: u64 = field(5).parse().unwrap_or(0);
                let total: u64 = field(6).parse().unwrap_or(0);
                let speed: u64 = field(7).parse().unwrap_or(0);
                let note = proto::unesc(&field(8));
                let had_token = self.downloads.contains_key(&token);
                // After a reconnect the helper queues the same file under a
                // new token. Replace the old row in place rather than adding
                // a duplicate or dropping the list to empty.
                let replaced = self
                    .downloads
                    .iter()
                    .find(|(old, d)| **old != token && d.user == user && d.path == path)
                    .map(|(old, _)| *old);
                let mut previous = self.downloads.get(&token).map(|d| d.state.clone());
                let mut slot = None;
                if let Some(old) = replaced {
                    if previous.is_none() {
                        previous = self.downloads.get(&old).map(|d| d.state.clone());
                    }
                    self.downloads.remove(&old);
                    if let Some(pos) = self.order.iter().position(|t| *t == old) {
                        self.order.remove(pos);
                        slot = Some(pos);
                    }
                }
                let (tag, tone) = transfer_tag(&state, bytes, total);
                let label = basename(&path);
                let meta = transfer_meta(&user, &state, bytes, total, speed, &note);
                self.downloads.insert(
                    token,
                    DlView {
                        token,
                        label,
                        meta,
                        tag,
                        tone,
                        state: state.clone(),
                        user,
                        path,
                        bytes,
                        total,
                        speed,
                        note,
                    },
                );
                if !had_token {
                    if let Some(pos) = slot {
                        let pos = pos.min(self.order.len());
                        self.order.insert(pos, token);
                    } else {
                        self.order.push(token);
                    }
                    self.dl_list.set_len(self.order.len());
                }
                self.refresh_download_context();
                if let Some(previous) = previous {
                    let name = self
                        .downloads
                        .get(&token)
                        .map(|d| basename(&d.path))
                        .unwrap_or_default();
                    if previous != "done" && state == "done" {
                        cx.sound(Sound::Notice);
                        if cx.in_front() {
                            cx.toast_tone(Tone::Ok, &format!("Downloaded {name}"));
                        } else {
                            // Behind another app or with the screen dark, a
                            // notice waits in the shell until the user looks.
                            cx.post_with(
                                "download",
                                "Download complete",
                                &name,
                                Post {
                                    tone: Tone::Ok,
                                    ..Post::default()
                                },
                            );
                        }
                    } else if previous != "failed" && state == "failed" {
                        let note = self
                            .downloads
                            .get(&token)
                            .map(|d| d.note.clone())
                            .unwrap_or_default();
                        let body = if note.is_empty() {
                            name.clone()
                        } else {
                            format!("{name}: {note}")
                        };
                        if cx.in_front() {
                            cx.toast_tone(Tone::Critical, &format!("Failed {name}"));
                        } else {
                            cx.post_with(
                                "download-failed",
                                "Download failed",
                                &body,
                                Post {
                                    tone: Tone::Critical,
                                    ..Post::default()
                                },
                            );
                        }
                    }
                }
                return true;
            }
            "dl_remove" => {
                let Ok(token) = field(1).parse::<u32>() else {
                    return false;
                };
                self.downloads.remove(&token);
                self.order.retain(|t| *t != token);
                self.dl_list.set_len(self.order.len());
                self.refresh_download_context();
                return true;
            }
            "dls_clear" => {
                self.clear_downloads();
                return true;
            }
            "log" => {
                let text = proto::unesc(&field(1));
                if !text.is_empty() {
                    cx.toast(&text);
                }
            }
            _ => return false,
        }
        true
    }
}

impl Page for App {
    fn title(&self) -> &str {
        match self.view {
            View::Folder => self
                .folder
                .as_ref()
                .map_or("Soulseek", |page| page.title.as_str()),
            View::User => self
                .user_page
                .as_ref()
                .map_or("Soulseek", |page| page.title.as_str()),
            _ => "Soulseek",
        }
    }

    fn context(&self) -> Option<&str> {
        match self.view {
            View::Search if !self.search_context.is_empty() => Some(&self.search_context),
            View::Folder => self.folder.as_ref().map(|page| page.context.as_str()),
            View::User => self.user_page.as_ref().map(|page| page.context.as_str()),
            View::Downloads if !self.downloads_context.is_empty() => Some(&self.downloads_context),
            View::History if !self.history_context.is_empty() => Some(&self.history_context),
            _ => None,
        }
    }

    fn icon(&self) -> &str {
        "music"
    }

    fn about(&self) -> &str {
        "Search the Soulseek network, browse a user's folders, queue a file \
         or a whole folder, and follow the transfers here. Searches and \
         transfers run in a helper beside the app, so the screen keeps taking \
         keys while they work and the transfers keep going while the app is \
         behind another one. If the server drops the session, the app \
         reconnects and puts the queue back. A finished download posts a \
         notice."
    }

    fn status(&self) -> Option<(&str, Tone)> {
        match self.mode {
            Mode::Online if self.view == View::Search && !self.search_count.is_empty() => {
                Some((&self.search_count, Tone::Info))
            }
            Mode::Online if self.searching => Some(("search", Tone::Info)),
            Mode::Online => Some(("online", Tone::Ok)),
            Mode::Connecting => Some(("wait", Tone::Info)),
            Mode::Offline => Some(("offline", Tone::Warning)),
            Mode::Login => None,
        }
    }

    fn bars(&self) -> Bars {
        match self.mode {
            Mode::Login => Bars::top().hints([("Esc", "cancel"), ("Enter", "connect")]),
            Mode::Connecting => {
                Bars::top().chip(6, Chip::new("x", "Stop").runs(STOP_CONNECT).danger())
            }
            Mode::Offline => Bars::top()
                .chip(5, Chip::new("wifi", "Connect").runs(CONNECT))
                .chip(7, Chip::new("user", "Account").runs(ACCOUNT)),
            Mode::Online => match self.view {
                View::Downloads => Bars::top()
                    .chip(5, Chip::new("search", "Find").runs(FIND))
                    .chip(6, Chip::new("eraser", "Clear").runs(CLEAR_FINISHED))
                    .chip(7, Chip::new("x", "Stop").runs(CANCEL).danger()),
                View::Folder => Bars::top()
                    .chip(5, Chip::new("download", "File").runs(DOWNLOAD_FILE))
                    .chip(6, Chip::new("download", "Loads").runs(DOWNLOADS))
                    .chip(7, Chip::new("download", "All").runs(GET_FOLDER)),
                View::User => Bars::top()
                    .chip(5, Chip::new("search", "Find").runs(FIND))
                    .chip(6, Chip::new("download", "Loads").runs(DOWNLOADS))
                    .chip(7, Chip::new("download", "Get").runs(GET_FOLDER)),
                View::History => Bars::top()
                    .chip(5, Chip::new("search", "Find").runs(FIND))
                    .chip(6, Chip::new("download", "Loads").runs(DOWNLOADS))
                    .chip(
                        7,
                        Chip::new("trash-2", "Delete").runs(REMOVE_HISTORY).danger(),
                    ),
                View::Search if self.editing => {
                    Bars::top().hints([("Esc", "results"), ("Enter", "search")])
                }
                View::Search => {
                    let mut bars = Bars::top()
                        .chip(5, Chip::new("search", "Find").runs(FIND))
                        .chip(6, Chip::new("download", "Loads").runs(DOWNLOADS));
                    bars = bars.chip(
                        7,
                        if self.searching {
                            Chip::new("x", "Stop").runs(STOP).danger()
                        } else {
                            Chip::new("clock", "History").runs(AGAIN)
                        },
                    );
                    bars
                }
            },
        }
    }

    fn commands(&self, c: &mut Commands) {
        match self.mode {
            Mode::Login => {}
            Mode::Connecting => {
                c.add(Command::action(
                    STOP_CONNECT,
                    if self.reconnecting {
                        "Stop reconnecting"
                    } else {
                        "Cancel sign-in"
                    },
                ));
            }
            Mode::Offline => {
                c.add(Command::action(CONNECT, "Connect").keys("g"));
                c.add(Command::action(ACCOUNT, "Account").keys("a").opens());
                c.group("Settings");
                c.add(
                    Command::action(FOLDER, "Download location")
                        .keys("p")
                        .opens(),
                );
            }
            Mode::Online => match self.view {
                View::Search => {
                    c.add(Command::action(FIND, "Find").keys("s").opens());
                    c.add(Command::action(DOWNLOADS, "Downloads").keys("d").opens());
                    c.add(Command::action(AGAIN, "Search history").keys("r"));
                    c.add(Command::action(CLEAR_RESULTS, "Clear results").keys("e"));
                    if self.selected_hit().is_some() {
                        c.group("Folder");
                        c.add(Command::action(OPEN_FOLDER, "Open folder"));
                        c.add(Command::action(GET_FOLDER, "Download folder"));
                        c.group("User");
                        c.add(Command::action(BROWSE_USER, "Browse user's folders"));
                    }
                }
                View::Downloads => {
                    c.add(Command::action(FIND, "Search").keys("s").opens());
                    c.add(Command::action(CANCEL, "Stop transfer").keys("Del"));
                    c.add(Command::action(CANCEL_ALL, "Cancel all transfers"));
                    c.add(Command::action(CLEAR_FINISHED, "Clear finished").keys("Bksp"));
                }
                View::Folder => {
                    c.add(Command::action(FIND, "Search").keys("s").opens());
                    c.add(Command::action(DOWNLOADS, "Downloads").keys("d").opens());
                    c.group("Folder");
                    c.add(Command::action(DOWNLOAD_FILE, "Download file"));
                    c.add(Command::action(GET_FOLDER, "Download folder"));
                    c.group("User");
                    c.add(Command::action(BROWSE_USER, "Browse user's folders"));
                }
                View::User => {
                    c.add(Command::action(FIND, "Search").keys("s").opens());
                    c.add(Command::action(DOWNLOADS, "Downloads").keys("d").opens());
                    c.group("Folder");
                    c.add(Command::action(OPEN_FOLDER, "Open folder"));
                    c.add(Command::action(GET_FOLDER, "Download folder"));
                }
                View::History => {
                    c.add(Command::action(FIND, "Search").keys("s").opens());
                    c.add(Command::action(DOWNLOADS, "Downloads").keys("d").opens());
                    c.add(Command::action(REMOVE_HISTORY, "Remove query").keys("Del"));
                    c.add(Command::action(CLEAR_HISTORY, "Clear history").confirm());
                }
            },
        }
        if self.mode == Mode::Online {
            c.group("Account");
            c.add(
                Command::action(FOLDER, "Download location")
                    .keys("p")
                    .opens(),
            );
            c.add(Command::action(LOGOUT, "Log out").keys("L"));
        }
    }

    fn start(&mut self, cx: &mut Cx) {
        let saved_user = cx.settings().get_str(KEY_USER).unwrap_or("").to_string();
        if self.username.is_empty() {
            self.username = saved_user;
        }
        self.download_dir = cx
            .settings()
            .get_str(KEY_DIR)
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("/tmp"))
                    .join("Downloads/Soulseek")
            });
        let _ = std::fs::create_dir_all(&self.download_dir);
        self.history = decode_history(cx.settings().get_str(KEY_HISTORY).unwrap_or(""));
        self.history_list.set_len(self.history.len());
        self.history_context = if self.history.is_empty() {
            "empty".into()
        } else {
            format!("{} saved", self.history.len())
        };

        let mut keyring = Keyring::connect();
        if !self.username.is_empty()
            && let Lookup::Found(secret) = keyring.lookup(&Self::keyring_attrs(&self.username))
            && let Some(text) = secret.as_str()
        {
            self.set_password(text.to_string());
        }

        self.form = Form::new()
            .text("Username")
            .with(&self.username)
            .placeholder("your Soulseek login")
            .password("Password")
            .with(&self.password)
            .placeholder("your password");
        if self.username.is_empty() || self.password.is_empty() {
            self.mode = Mode::Login;
        } else {
            self.mode = Mode::Offline;
        }
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        match self.mode {
            Mode::Login => {
                if self.form.key(key) == Some(Edit::Submit) {
                    self.submit_login(cx);
                }
            }
            Mode::Offline => {
                if key == Key::Enter {
                    self.connect(cx);
                }
            }
            Mode::Connecting => {}
            Mode::Online => {
                if self.view == View::Search && self.editing {
                    if self.query.key(key) == Some(Edit::Submit) {
                        self.start_search(cx);
                    }
                    return;
                }
                match self.view {
                    View::Search => {
                        if let Some(Action::Open(i)) = self.list.key(key) {
                            self.queue_download(i, cx);
                        }
                    }
                    View::Downloads => {
                        if let Some(Action::Open(_)) = self.dl_list.key(key) {
                            self.enter_transfer(cx);
                        }
                    }
                    View::Folder => {
                        if let Some(page) = self.folder.as_mut()
                            && let Some(Action::Open(_)) = page.list.key(key)
                        {
                            self.queue_folder_file(cx);
                        }
                    }
                    View::User => {
                        if let Some(page) = self.user_page.as_mut()
                            && let Some(Action::Open(_)) = page.list.key(key)
                        {
                            self.open_user_folder(cx);
                        }
                    }
                    View::History => {
                        if key == Key::Delete {
                            self.remove_history(cx);
                        } else if let Some(Action::Open(_)) = self.history_list.key(key) {
                            self.repeat_history(cx);
                        }
                    }
                }
            }
        }
    }

    fn command(&mut self, id: u32, _: Step, cx: &mut Cx) {
        match id {
            CONNECT => match self.mode {
                Mode::Login => self.submit_login(cx),
                Mode::Offline => self.connect(cx),
                _ => {}
            },
            ACCOUNT => self.open_login(cx),
            FIND => {
                if self.mode == Mode::Online {
                    self.view = View::Search;
                    self.editing = true;
                }
            }
            DOWNLOADS => {
                if self.mode == Mode::Online {
                    if self.view != View::Downloads {
                        self.downloads_back = Some((self.view, self.editing));
                    }
                    self.view = View::Downloads;
                    self.editing = false;
                }
            }
            AGAIN => {
                if self.mode == Mode::Online {
                    self.open_history();
                }
            }
            STOP => {
                self.send(&["cancel_search"]);
            }
            STOP_CONNECT => {
                self.send(&["cancel_login"]);
                self.mode = Mode::Offline;
                self.reconnecting = false;
                self.error.clear();
            }
            CLEAR_RESULTS => self.clear_results(),
            CLEAR_FINISHED => {
                self.send(&["clear"]);
            }
            CANCEL => self.ask_cancel(cx),
            CANCEL_ALL => self.ask_cancel_all(cx),
            REMOVE_HISTORY => self.remove_history(cx),
            CLEAR_HISTORY => self.clear_history(cx),
            OPEN_FOLDER => match self.view {
                View::Search => self.open_selected_folder(cx),
                View::User => self.open_user_folder(cx),
                _ => {}
            },

            GET_FOLDER => self.download_selected_folder(cx),
            DOWNLOAD_FILE => self.queue_folder_file(cx),
            BROWSE_USER => self.browse_selected_user(cx),
            LOGOUT => self.logout(cx),
            FOLDER if matches!(self.mode, Mode::Online | Mode::Offline) => {
                self.show_folder_dialog(cx);
            }
            _ => {}
        }
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        match (id, answer) {
            (CANCEL_DIALOG, Answer::Yes(_)) => {
                if let Some(token) = self.pending_cancel.take()
                    && let Some(dl) = self.downloads.get(&token)
                {
                    let user = dl.user.clone();
                    let path = dl.path.clone();
                    self.send(&["cancel", &proto::esc(&user), &proto::esc(&path)]);
                }
            }
            (CANCEL_DIALOG, _) => self.pending_cancel = None,
            (CANCEL_ALL_DIALOG, Answer::Yes(_)) => {
                if !self.send(&["cancel_all"]) {
                    cx.toast("Not connected");
                }
            }
            (FOLDER_DIALOG, Answer::Yes(path)) => self.set_folder(&path, cx),
            _ => {}
        }
    }

    fn back(&mut self, _cx: &mut Cx) -> bool {
        match self.mode {
            Mode::Login => {
                if self.username.is_empty() {
                    return true;
                }
                self.mode = Mode::Offline;
                false
            }
            Mode::Connecting => {
                self.send(&["cancel_login"]);
                self.mode = Mode::Offline;
                self.reconnecting = false;
                self.error.clear();
                false
            }
            Mode::Offline => true,
            Mode::Online => {
                if self.view == View::Downloads {
                    let (view, editing) =
                        self.downloads_back.take().unwrap_or((View::Search, false));
                    self.view = match view {
                        View::Folder if self.folder.is_some() => View::Folder,
                        View::User if self.user_page.is_some() => View::User,
                        View::History => View::History,
                        _ => View::Search,
                    };
                    self.editing = editing && self.view == View::Search;
                    return false;
                }
                if self.view == View::Folder {
                    let from_user = self.folder.as_ref().is_some_and(|page| page.from_user);
                    self.folder = None;
                    self.view = if from_user { View::User } else { View::Search };
                    return false;
                }
                if self.view == View::User {
                    self.user_page = None;
                    self.view = View::Search;
                    return false;
                }
                if self.view == View::History {
                    self.view = View::Search;
                    self.editing = self.history_back_editing;
                    return false;
                }
                if self.editing {
                    self.editing = false;
                    return false;
                }
                if !self.search_query.is_empty() || !self.results.is_empty() {
                    // Back to the field to refine the query; the results
                    // stay until Clear results (Bksp) says otherwise.
                    self.editing = true;
                    return false;
                }
                true
            }
        }
    }

    fn can_back(&self) -> bool {
        match self.mode {
            Mode::Online => {
                matches!(
                    self.view,
                    View::Downloads | View::Folder | View::User | View::History
                ) || self.editing
                    || !self.search_query.is_empty()
                    || !self.results.is_empty()
            }
            Mode::Login => !self.username.is_empty(),
            _ => false,
        }
    }

    fn typing(&self) -> bool {
        match self.mode {
            Mode::Login => true,
            Mode::Online => self.view == View::Search && self.editing,
            _ => false,
        }
    }

    fn ready(&mut self, _: Watch, cx: &mut Cx) {
        let mut messages = Vec::new();
        if let Some(side) = &self.side {
            while let Some(m) = side.recv() {
                messages.push(m);
            }
        }
        if messages.is_empty() {
            return;
        }
        let mut changed = false;
        for m in messages {
            changed |= self.handle(m, cx);
        }
        if changed {
            cx.redraw();
        }
    }

    fn exited(&mut self, _: i32, code: Option<i32>, cx: &mut Cx) {
        if self.side.is_none() {
            return;
        }
        if let Some(watch) = self.watch.take() {
            cx.unwatch(watch);
        }
        self.side = None;
        if self.mode != Mode::Online && self.mode != Mode::Connecting {
            return;
        }
        let reason = match code {
            Some(code) => format!("Network helper stopped ({code})"),
            None => "Network helper stopped".into(),
        };
        let now = Instant::now();
        let recent = self
            .last_helper_exit
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(60));
        self.helper_restarts = if recent {
            self.helper_restarts.saturating_add(1)
        } else {
            1
        };
        self.last_helper_exit = Some(now);
        let mut detail = reason;
        if !self.stopping
            && self.helper_restarts <= 3
            && !self.username.is_empty()
            && !self.password.is_empty()
        {
            self.error.clear();
            if self.ensure_helper(cx) && self.send_session() {
                self.mode = Mode::Connecting;
                self.reconnecting = true;
                self.searching = false;
                self.error = "Network helper restarted".into();
                if let Some(page) = self.folder.as_mut() {
                    page.loading = false;
                }
                if let Some(page) = self.user_page.as_mut() {
                    page.loading = false;
                }
                cx.redraw();
                return;
            }
            if !self.error.is_empty() {
                detail = self.error.clone();
            }
        }
        self.mode = Mode::Offline;
        self.folder = None;
        self.user_page = None;
        self.downloads_back = None;
        self.view = View::Search;
        self.error = detail;
        if cx.in_front() {
            cx.toast_tone(Tone::Critical, &self.error);
        } else {
            cx.post_with(
                "session",
                "Soulseek disconnected",
                &self.error,
                Post {
                    tone: Tone::Warning,
                    ..Post::default()
                },
            );
        }
    }

    fn network_changed(&mut self, _: &mut Cx) {
        if self.mode == Mode::Online || self.mode == Mode::Connecting {
            self.send(&["reconnect_now"]);
        }
    }

    fn stop(&mut self, _: &mut Cx) {
        self.stopping = true;
        self.send(&["quit"]);
        self.set_password(String::new());
    }

    fn detail(&self) -> Vec<(&str, String)> {
        if self.mode != Mode::Online {
            return Vec::new();
        }
        match self.view {
            View::Search => {
                let Some(hit) = self.results.get(self.list.selected()) else {
                    return Vec::new();
                };
                let mut out = vec![
                    ("File", hit.path.clone()),
                    ("User", hit.user.clone()),
                    ("Size", human_size(hit.size)),
                ];
                if hit.bitrate > 0 {
                    out.push(("Bitrate", format!("{} kbps", hit.bitrate)));
                }
                if hit.slots > 0 {
                    out.push(("Free slots", hit.slots.to_string()));
                }
                if hit.speed > 0 {
                    out.push(("Peer speed", format!("{}/s", human_size(hit.speed.into()))));
                }
                out
            }
            View::Downloads => {
                let Some(dl) = self.selected_download() else {
                    return Vec::new();
                };
                let mut out = vec![
                    ("File", dl.path.clone()),
                    ("User", dl.user.clone()),
                    ("Size", human_size(dl.total)),
                    ("State", dl.state.clone()),
                    (
                        "Progress",
                        format!("{} of {}", human_size(dl.bytes), human_size(dl.total)),
                    ),
                    ("Speed", format!("{}/s", human_size(dl.speed))),
                ];
                if !dl.note.is_empty() {
                    out.push(("Note", dl.note.clone()));
                }
                out
            }
            View::Folder => {
                let Some(page) = self.folder.as_ref() else {
                    return Vec::new();
                };
                let Some(file) = page.files.get(page.list.selected()) else {
                    return Vec::new();
                };
                let mut out = vec![
                    ("File", join_remote(&page.dir, &file.name)),
                    ("User", page.user.clone()),
                    ("Folder", page.dir.clone()),
                    ("Size", human_size(file.size)),
                ];
                if file.bitrate > 0 {
                    out.push(("Bitrate", format!("{} kbps", file.bitrate)));
                }
                if file.duration > 0 {
                    out.push(("Duration", format_duration(file.duration)));
                }
                out
            }
            View::User => {
                let Some(page) = self.user_page.as_ref() else {
                    return Vec::new();
                };
                let Some(dir) = page.dirs.get(page.list.selected()) else {
                    return Vec::new();
                };
                vec![("Folder", dir.name.clone()), ("User", page.user.clone())]
            }
            View::History => Vec::new(),
        }
    }

    fn draw(&self, ui: &mut Ui) {
        match self.mode {
            Mode::Login => {
                ui.form(&self.form);
                if !self.error.is_empty() {
                    ui.note(&self.error);
                }
            }
            Mode::Connecting => {
                if self.reconnecting {
                    if !self.error.is_empty() {
                        ui.note(&self.error);
                    }
                    ui.message("loader", "Reconnecting…");
                } else {
                    ui.note(&format!("Signing in as {}.", self.username));
                    ui.message("loader", "Connecting…");
                }
            }
            Mode::Offline => {
                ui.note(if self.username.is_empty() {
                    "Sign in to search and download."
                } else {
                    "Not connected. Your login is kept in the keyring."
                });
                ui.message("wifi-off", "Not connected");
            }
            Mode::Online => match self.view {
                View::Search => self.draw_search(ui),
                View::Downloads => self.draw_downloads(ui),
                View::Folder => self.draw_folder(ui),
                View::User => self.draw_user(ui),
                View::History => self.draw_history(ui),
            },
        }
    }
}

impl App {
    fn draw_search(&self, ui: &mut Ui) {
        if self.editing {
            ui.field(&self.query, "Search", true);
            ui.note("Enter to search · Esc to the results");
        }
        if self.results.is_empty() {
            if self.searching {
                ui.message("search", "Searching…");
            } else {
                ui.message("music", "No results yet");
            }
            return;
        }
        let rows: Vec<Row> = self
            .results
            .iter()
            .map(|hit| Row::info(&hit.label, &hit.right).note(&hit.note))
            .collect();
        ui.list(&self.list, &rows);
    }

    fn draw_downloads(&self, ui: &mut Ui) {
        if self.order.is_empty() {
            ui.message("download", "No transfers");
            return;
        }
        let rows: Vec<Row> = self
            .order
            .iter()
            .filter_map(|token| self.downloads.get(token))
            .map(|dl| Row::tag(&dl.label, &dl.tag, dl.tone).note(&dl.meta))
            .collect();
        ui.list(&self.dl_list, &rows);
    }

    fn draw_folder(&self, ui: &mut Ui) {
        let Some(page) = self.folder.as_ref() else {
            ui.message("music", "No folder");
            return;
        };
        if page.files.is_empty() {
            ui.message(
                if page.loading { "loader" } else { "folder" },
                if page.loading {
                    "Reading folder…"
                } else {
                    "No files in this folder"
                },
            );
            return;
        }
        let rows: Vec<Row> = page
            .files
            .iter()
            .map(|file| Row::info(&file.label, &file.right).note(&file.note))
            .collect();
        ui.list(&page.list, &rows);
    }

    fn draw_history(&self, ui: &mut Ui) {
        if self.history.is_empty() {
            ui.message("clock", "No saved searches");
            return;
        }
        let rows: Vec<Row> = self
            .history
            .iter()
            .map(|query| {
                if query.to_lowercase() == self.search_query.to_lowercase() {
                    Row::info(query, "current")
                } else {
                    Row::text(query)
                }
            })
            .collect();
        ui.list(&self.history_list, &rows);
    }

    fn draw_user(&self, ui: &mut Ui) {
        let Some(page) = self.user_page.as_ref() else {
            ui.message("user", "No user");
            return;
        };
        if page.dirs.is_empty() {
            ui.message(
                if page.loading { "loader" } else { "folder" },
                if page.loading {
                    "Reading shares…"
                } else {
                    "No folders in this share"
                },
            );
            return;
        }
        let rows: Vec<Row> = page
            .dirs
            .iter()
            .map(|dir| Row::info(&dir.label, &dir.right).note(&dir.note))
            .collect();
        ui.list(&page.list, &rows);
    }
}

fn is_terminal(state: &str) -> bool {
    matches!(state, "done" | "cancelled" | "failed" | "timeout")
}

fn transfer_meta(
    user: &str,
    state: &str,
    bytes: u64,
    total: u64,
    speed: u64,
    note: &str,
) -> String {
    let mut parts = vec![user.to_string()];
    match state {
        "active" => {
            if speed > 0 {
                parts.push(format!("{}/s", human_size(speed)));
            }
            parts.push(format!("{} of {}", human_size(bytes), human_size(total)));
        }
        "queued" => parts.push(if note.is_empty() {
            "queued".into()
        } else {
            note.to_string()
        }),
        "paused" => parts.push("paused".into()),
        "done" => parts.push(human_size(total)),
        "cancelled" => parts.push("stopped".into()),
        "failed" | "timeout" => {
            parts.push(if state == "timeout" {
                "timeout".into()
            } else {
                "failed".into()
            });
            if !note.is_empty() {
                parts.push(note.to_string());
            }
        }
        _ => parts.push(state.to_string()),
    }
    parts.join(" · ")
}

fn transfer_tag(state: &str, bytes: u64, total: u64) -> (String, Tone) {
    match state {
        "active" => {
            let pct = bytes
                .saturating_mul(100)
                .checked_div(total)
                .unwrap_or(0)
                .min(100) as u8;
            (format!("{pct}%"), Tone::Info)
        }
        "queued" => ("queue".into(), Tone::Info),
        "paused" => ("paused".into(), Tone::Warning),
        "done" => ("done".into(), Tone::Ok),
        "failed" => ("failed".into(), Tone::Critical),
        "timeout" => ("timeout".into(), Tone::Critical),
        "cancelled" => ("stopped".into(), Tone::Info),
        _ => (state.to_string(), Tone::Info),
    }
}

fn basename(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .find(|p| !p.is_empty())
        .unwrap_or(path)
        .to_string()
}

fn decode_history(text: &str) -> Vec<String> {
    text.split('\n')
        .map(proto::unesc)
        .filter(|query| !query.is_empty())
        .take(MAX_HISTORY)
        .collect()
}

fn encode_history(history: &[String]) -> String {
    history
        .iter()
        .map(|query| proto::esc(query))
        .collect::<Vec<_>>()
        .join("\n")
}

fn parent_dir(path: &str) -> &str {
    path.rfind(['\\', '/'])
        .map_or("", |i| path.get(..i).unwrap_or(""))
}

fn same_dir(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> String {
        s.replace('/', "\\").trim_end_matches('\\').to_lowercase()
    }
    norm(a) == norm(b)
}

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

/// A share path without its `@@alias` root, for the second row of a folder:
/// the user is already in the bar, so only the path below their share helps.
fn display_dir(path: &str) -> String {
    let mut parts = path
        .split(['\\', '/'])
        .filter(|part| !part.is_empty())
        .peekable();
    if parts.peek().is_some_and(|part| part.starts_with("@@")) {
        parts.next();
    }
    parts.collect::<Vec<_>>().join("/")
}

fn search_note(user: &str, path: &str, bitrate: u32, slots: u8, speed: u32) -> String {
    let folder = basename(parent_dir(path));
    let mut parts = vec![user.to_string()];
    if !folder.is_empty() {
        parts.push(folder);
    }
    if bitrate > 0 {
        parts.push(format!("{bitrate}k"));
    }
    if slots > 0 {
        parts.push(format!("{slots} free"));
    }
    if speed > 0 {
        parts.push(format!("{}/s", human_size(speed.into())));
    }
    parts.join(" · ")
}

fn quality_note(bitrate: u32, duration: u32) -> String {
    let mut parts = Vec::new();
    if bitrate > 0 {
        parts.push(format!("{bitrate} kbps"));
    }
    if duration > 0 {
        parts.push(format_duration(duration));
    }
    parts.join(" · ")
}

fn format_duration(seconds: u32) -> String {
    let minutes = seconds / 60;
    let seconds = seconds % 60;
    format!("{minutes}:{seconds:02}")
}

fn folder_context(user: &str, files: usize) -> String {
    if files == 0 {
        user.to_string()
    } else {
        format!("{user} · {files}")
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "kB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Zeroes a password's bytes so the compiler can't leave them behind.
fn wipe(s: &mut String) {
    // SAFETY: writing zero bytes over the string's live buffer, then
    // clearing it through the normal API.
    unsafe {
        let bytes = s.as_mut_vec();
        for b in bytes.iter_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    s.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use gh0st_app::testing::Driver;

    #[test]
    fn sizes_read_the_way_people_say_them() {
        assert_eq!(human_size(900), "900 B");
        assert_eq!(human_size(1500), "1.5 kB");
        assert_eq!(human_size(4_200_000), "4.2 MB");
    }

    #[test]
    fn a_remote_path_loses_its_folders() {
        assert_eq!(basename("@@abc\\Music\\Song.flac"), "Song.flac");
        assert_eq!(basename("Music/Song.mp3"), "Song.mp3");
        assert_eq!(basename("Song.mp3"), "Song.mp3");
    }

    #[test]
    fn a_percentage_stops_at_a_hundred() {
        assert_eq!(transfer_tag("active", 50, 100).0, "50%");
        assert_eq!(transfer_tag("active", 200, 100).0, "100%");
        assert_eq!(transfer_tag("done", 0, 0).0, "done");
    }

    /// The page a test draws: the real one with its `start` skipped, so no
    /// settings, keyring or helper is touched.
    struct Demo(App);

    impl Page for Demo {
        fn title(&self) -> &str {
            self.0.title()
        }
        fn status(&self) -> Option<(&str, Tone)> {
            self.0.status()
        }
        fn bars(&self) -> Bars {
            self.0.bars()
        }
        fn typing(&self) -> bool {
            self.0.typing()
        }
        fn draw(&self, ui: &mut Ui) {
            self.0.draw(ui)
        }
        fn commands(&self, c: &mut Commands) {
            self.0.commands(c)
        }
        fn command(&mut self, id: u32, step: Step, cx: &mut Cx) {
            self.0.command(id, step, cx)
        }
        fn key(&mut self, key: Key, cx: &mut Cx) {
            if key == Key::Char('q') {
                // A stand-in for a helper event, so a test can drive the
                // background-notice path without a process.
                let fields = vec![
                    "dl".into(),
                    "7".into(),
                    "Aphex Twin".into(),
                    "@@abc\\Music\\Xtal.flac".into(),
                    "done".into(),
                    "48200000".into(),
                    "48200000".into(),
                    "0".into(),
                    "".into(),
                ];
                let _ = self.0.handle(fields, cx);
            } else {
                self.0.key(key, cx);
            }
        }
    }

    fn online_search() -> App {
        let mut app = App::new();
        app.mode = Mode::Online;
        app.view = View::Search;
        app.search_query = "ambient".into();
        app.found = 8;
        app.editing = false;
        app.results.push(Hit {
            label: "Xtal.flac".into(),
            note: "Aphex Twin · Music · 1411k · 1 free · 1.2 MB/s".into(),
            right: "48.2 MB".into(),
            user: "Aphex Twin".into(),
            path: "@@abc\\Music\\Xtal.flac".into(),
            size: 48_200_000,
            bitrate: 1411,
            slots: 1,
            speed: 1_200_000,
        });
        app.results.push(Hit {
            label: "a very long track name that must elide.flac".into(),
            note: "A very long user name · Music · 320k".into(),
            right: "8.9 MB".into(),
            user: "A very long user name".into(),
            path: "@@abc\\Music\\long.flac".into(),
            size: 8_900_000,
            bitrate: 320,
            slots: 0,
            speed: 0,
        });
        app.list.set_len(app.results.len());
        app
    }

    fn online_folder() -> App {
        let mut app = App::new();
        app.mode = Mode::Online;
        app.view = View::Folder;
        app.editing = false;
        let mut list = List::stopping();
        list.set_len(2);
        app.folder = Some(FolderPage {
            user: "Aphex Twin".into(),
            dir: "@@abc\\Music\\Selected Ambient Works".into(),
            title: "Selected Ambient Works".into(),
            context: "Aphex Twin · 2".into(),
            files: vec![
                FolderFile {
                    label: "Xtal.flac".into(),
                    note: "1411 kbps · 4:53".into(),
                    right: "48.2 MB".into(),
                    name: "Xtal.flac".into(),
                    size: 48_200_000,
                    bitrate: 1411,
                    duration: 293,
                },
                FolderFile {
                    label: "Tha.flac".into(),
                    note: "1411 kbps · 9:01".into(),
                    right: "12.1 MB".into(),
                    name: "Tha.flac".into(),
                    size: 12_100_000,
                    bitrate: 1411,
                    duration: 541,
                },
            ],
            total: 2,
            loading: false,
            list,
            from_user: false,
        });
        app
    }

    fn online_user() -> App {
        let mut app = App::new();
        app.mode = Mode::Online;
        app.view = View::User;
        app.editing = false;
        let mut list = List::stopping();
        list.set_len(2);
        app.user_page = Some(UserPage {
            user: "Aphex Twin".into(),
            title: "Aphex Twin".into(),
            context: "2 folders".into(),
            dirs: vec![
                DirView {
                    label: "Selected Ambient Works".into(),
                    note: "Music/Selected Ambient Works".into(),
                    right: "23 · 1.4 GB".into(),
                    name: "@@abc\\Music\\Selected Ambient Works".into(),
                },
                DirView {
                    label: "Classics".into(),
                    note: "Music/Classics".into(),
                    right: "14 · 810 MB".into(),
                    name: "@@abc\\Music\\Classics".into(),
                },
            ],
            loading: false,
            list,
        });
        app
    }

    fn online_history() -> App {
        let mut app = App::new();
        app.mode = Mode::Online;
        app.view = View::History;
        app.editing = false;
        app.history = vec!["ambient".into(), "aphex twin".into(), "burial".into()];
        app.history_context = "3 saved".into();
        app.history_list.set_len(app.history.len());
        app
    }

    fn online_downloads() -> App {
        let mut app = App::new();
        app.mode = Mode::Online;
        app.view = View::Downloads;
        app.editing = false;
        let token = 7;
        app.order.push(token);
        app.downloads.insert(
            token,
            DlView {
                token,
                label: "Xtal.flac".into(),
                meta: "Aphex Twin · 900.0 kB/s · 20.0 MB of 48.2 MB".into(),
                tag: "42%".into(),
                tone: Tone::Info,
                state: "active".into(),
                user: "Aphex Twin".into(),
                path: "@@abc\\Music\\Xtal.flac".into(),
                bytes: 20_000_000,
                total: 48_200_000,
                speed: 900_000,
                note: String::new(),
            },
        );
        app.dl_list.set_len(app.order.len());
        app.refresh_download_context();
        app
    }

    fn login_app() -> App {
        let mut app = App::new();
        app.username = "testuser".into();
        app.password = "hunter2".into();
        app.form = Form::new()
            .text("Username")
            .with("testuser")
            .password("Password")
            .with("hunter2");
        app.mode = Mode::Login;
        app
    }

    fn offline_app() -> App {
        let mut app = App::new();
        app.username = "testuser".into();
        app.password = "hunter2".into();
        app.mode = Mode::Offline;
        app
    }

    /// A Demo that leaves the parse state where a test can read it after
    /// a key: the query text and how many results are still held.
    struct ProbeDemo {
        demo: Demo,
        probe: std::rc::Rc<std::cell::RefCell<(String, usize)>>,
    }

    impl Page for ProbeDemo {
        fn title(&self) -> &str {
            self.demo.title()
        }
        fn status(&self) -> Option<(&str, Tone)> {
            self.demo.status()
        }
        fn bars(&self) -> Bars {
            self.demo.bars()
        }
        fn typing(&self) -> bool {
            self.demo.typing()
        }
        fn draw(&self, ui: &mut Ui) {
            self.demo.draw(ui)
        }
        fn commands(&self, c: &mut Commands) {
            self.demo.commands(c)
        }
        fn command(&mut self, id: u32, step: Step, cx: &mut Cx) {
            self.demo.command(id, step, cx)
        }
        fn key(&mut self, key: Key, cx: &mut Cx) {
            if key == Key::Char('w') {
                let _ = self.demo.0.handle(
                    vec![
                        "state".into(),
                        "reconnecting".into(),
                        "connection dropped; retrying in 2s".into(),
                    ],
                    cx,
                );
            } else if key == Key::Char('y') {
                let _ = self
                    .demo
                    .0
                    .handle(vec!["state".into(), "online".into(), "testuser".into()], cx);
            } else {
                self.demo.key(key, cx);
            }
            *self.probe.borrow_mut() = (
                self.demo.0.query.text().to_string(),
                self.demo.0.results.len(),
            );
        }
    }

    #[test]
    fn a_reconnect_keeps_the_search_results() {
        let mut app = online_search();
        app.editing = false;
        app.query.set("ambient");
        let probe = std::rc::Rc::new(std::cell::RefCell::new((String::new(), 0)));
        let mut d = Driver::new(ProbeDemo {
            demo: Demo(app),
            probe: probe.clone(),
        });
        d.keys("w");
        let (text, results) = probe.borrow().clone();
        assert_eq!(text, "ambient", "reconnecting kept the query");
        assert_eq!(results, 2, "reconnecting kept the results");
        d.keys("y");
        let (text, results) = probe.borrow().clone();
        assert_eq!(text, "ambient", "online kept the query");
        assert_eq!(results, 2, "online kept the results");
    }

    type ReconnectState = (usize, Vec<u32>, View, bool);

    /// A view onto the transfer list and page after a reconnect, driven by
    /// stand-in keys: `w` reconnecting, `y` online, `q` a new dl event.
    struct ReconnectProbe {
        demo: Demo,
        probe: std::rc::Rc<std::cell::RefCell<ReconnectState>>,
    }

    impl Page for ReconnectProbe {
        fn title(&self) -> &str {
            self.demo.title()
        }
        fn status(&self) -> Option<(&str, Tone)> {
            self.demo.status()
        }
        fn bars(&self) -> Bars {
            self.demo.bars()
        }
        fn typing(&self) -> bool {
            self.demo.typing()
        }
        fn draw(&self, ui: &mut Ui) {
            self.demo.draw(ui)
        }
        fn commands(&self, c: &mut Commands) {
            self.demo.commands(c)
        }
        fn command(&mut self, id: u32, step: Step, cx: &mut Cx) {
            self.demo.command(id, step, cx);
        }
        fn key(&mut self, key: Key, cx: &mut Cx) {
            match key {
                Key::Char('w') => {
                    let _ = self.demo.0.handle(
                        vec![
                            "state".into(),
                            "reconnecting".into(),
                            "connection dropped; retrying in 2s".into(),
                        ],
                        cx,
                    );
                }
                Key::Char('y') => {
                    let _ = self
                        .demo
                        .0
                        .handle(vec!["state".into(), "online".into(), "testuser".into()], cx);
                }
                Key::Char('q') => {
                    let _ = self.demo.0.handle(
                        vec![
                            "dl".into(),
                            "8".into(),
                            "Aphex Twin".into(),
                            "@@abc\\Music\\Xtal.flac".into(),
                            "active".into(),
                            "22000000".into(),
                            "48200000".into(),
                            "0".into(),
                            "".into(),
                        ],
                        cx,
                    );
                }
                _ => self.demo.key(key, cx),
            }
            let loading = self.demo.0.folder.as_ref().is_some_and(|page| page.loading);
            *self.probe.borrow_mut() = (
                self.demo.0.downloads.len(),
                self.demo.0.order.clone(),
                self.demo.0.view,
                loading,
            );
        }
    }

    #[test]
    fn a_reconnect_keeps_the_transfer_rows_and_replaces_them_in_place() {
        let probe = std::rc::Rc::new(std::cell::RefCell::new((
            0,
            Vec::new(),
            View::Search,
            false,
        )));
        let mut d = Driver::new(ReconnectProbe {
            demo: Demo(online_downloads()),
            probe: probe.clone(),
        });
        d.keys("w");
        let (count, order, view, _) = probe.borrow().clone();
        assert_eq!(count, 1, "reconnecting kept the transfer row");
        assert_eq!(order, vec![7]);
        assert_eq!(view, View::Downloads, "reconnecting kept the page");

        d.keys("y");
        let (count, order, view, _) = probe.borrow().clone();
        assert_eq!(count, 1);
        assert_eq!(order, vec![7]);
        assert_eq!(view, View::Downloads);

        d.keys("q");
        let (count, order, view, _) = probe.borrow().clone();
        assert_eq!(count, 1, "new token replaced the old row");
        assert_eq!(order, vec![8], "the row kept its place");
        assert_eq!(view, View::Downloads);
    }

    #[test]
    fn a_reconnect_keeps_an_open_folder_and_stops_its_spinner() {
        let probe = std::rc::Rc::new(std::cell::RefCell::new((
            0,
            Vec::new(),
            View::Search,
            false,
        )));
        let mut app = online_folder();
        if let Some(page) = app.folder.as_mut() {
            page.loading = true;
        }
        let mut d = Driver::new(ReconnectProbe {
            demo: Demo(app),
            probe: probe.clone(),
        });
        d.keys("w");
        let (_, _, view, loading) = probe.borrow().clone();
        assert_eq!(view, View::Folder, "reconnecting kept the folder page");
        assert!(
            !loading,
            "a folder request from the old client stopped loading"
        );
    }

    #[test]
    fn backspace_edits_the_query_in_search_mode() {
        let mut app = online_search();
        app.editing = true;
        app.query.set("ambient");
        let probe = std::rc::Rc::new(std::cell::RefCell::new((String::new(), 0)));
        let mut d = Driver::new(ProbeDemo {
            demo: Demo(app),
            probe: probe.clone(),
        });
        d.keys("backspace");
        let (text, results) = probe.borrow().clone();
        assert_eq!(text, "ambien");
        assert_eq!(results, 2, "Backspace must not clear the results");
    }

    fn connecting_app() -> App {
        let mut app = App::new();
        app.username = "testuser".into();
        app.password = "hunter2".into();
        app.mode = Mode::Connecting;
        app
    }

    fn reconnecting_app() -> App {
        let mut app = connecting_app();
        app.reconnecting = true;
        app.error = "connection dropped; retrying in 2s".into();
        app
    }

    #[test]
    fn the_login_offline_and_connecting_pages_keep_the_design_lint_clean() {
        for (w, h) in [(320, 170), (320, 240)] {
            let mut d = Driver::sized(Demo(login_app()), w, h);
            d.keys("wait 100");
            assert!(d.lint().is_empty(), "login {w}x{h}: {:?}", d.lint());

            let mut d = Driver::sized(Demo(offline_app()), w, h);
            d.keys("wait 100");
            assert!(d.lint().is_empty(), "offline {w}x{h}: {:?}", d.lint());

            let mut d = Driver::sized(Demo(connecting_app()), w, h);
            d.keys("wait 100");
            assert!(d.lint().is_empty(), "connecting {w}x{h}: {:?}", d.lint());

            let mut d = Driver::sized(Demo(reconnecting_app()), w, h);
            d.keys("wait 100");
            assert!(d.lint().is_empty(), "reconnecting {w}x{h}: {:?}", d.lint());
        }
    }

    #[test]
    fn a_download_finished_behind_posts_a_notice() {
        let mut d = Driver::new(Demo(online_downloads()));
        d.pause();
        d.keys("q");
        let notices = d.notices();
        assert!(
            notices
                .iter()
                .any(|n| n.tag == "download" && n.title == "Download complete"),
            "{notices:?}"
        );
    }

    #[test]
    fn arrows_move_instead_of_running_actions() {
        // Fn+F is Up, and bare F is the same arrow on a page that isn't
        // typing. Neither may run the old "f" command for the download
        // folder.
        for keys in ["up", "f", "fn+f"] {
            let mut d = Driver::new(Demo(online_search()));
            d.keys(keys);
            assert!(
                d.dialog().is_none(),
                "{keys} opened a dialog: {:?}",
                d.dialog()
            );
        }
        // Fn+X is Down, and bare X the same arrow. It must not run the old
        // "x" command that stopped a transfer.
        for keys in ["down", "x", "fn+x"] {
            let mut d = Driver::new(Demo(online_downloads()));
            d.keys(keys);
            assert!(
                d.dialog().is_none(),
                "{keys} opened a dialog: {:?}",
                d.dialog()
            );
        }
        // Enter on a running transfer must not arm a cancel either: Stop
        // is the chip on 7 and Del.
        let mut d = Driver::new(Demo(online_downloads()));
        d.keys("enter");
        assert!(d.dialog().is_none(), "Enter opened a cancel dialog");
    }

    #[test]
    fn the_search_page_keeps_the_design_lint_clean() {
        for (w, h) in [(320, 170), (320, 240)] {
            let mut d = Driver::sized(Demo(online_search()), w, h);
            d.keys("wait 100");
            assert!(d.lint().is_empty(), "{w}x{h}: {:?}", d.lint());
        }
    }

    #[test]
    fn the_transfer_page_keeps_the_design_lint_clean() {
        for (w, h) in [(320, 170), (320, 240)] {
            let mut d = Driver::sized(Demo(online_downloads()), w, h);
            d.keys("wait 100");
            assert!(d.lint().is_empty(), "{w}x{h}: {:?}", d.lint());
        }
    }

    #[test]
    fn the_folder_and_user_pages_keep_the_design_lint_clean() {
        for (w, h) in [(320, 170), (320, 240)] {
            let mut d = Driver::sized(Demo(online_folder()), w, h);
            d.keys("wait 100");
            assert!(d.lint().is_empty(), "folder {w}x{h}: {:?}", d.lint());

            let mut d = Driver::sized(Demo(online_user()), w, h);
            d.keys("wait 100");
            assert!(d.lint().is_empty(), "user {w}x{h}: {:?}", d.lint());

            let mut d = Driver::sized(Demo(online_history()), w, h);
            d.keys("wait 100");
            assert!(d.lint().is_empty(), "history {w}x{h}: {:?}", d.lint());
        }
    }

    #[test]
    fn a_query_history_round_trips_through_the_config_string() {
        let queries: Vec<String> = vec!["ambient".into(), "a\tb%c".into(), "48 000".into()];
        assert_eq!(decode_history(&encode_history(&queries)), queries);
        assert_eq!(decode_history(""), Vec::<String>::new());
    }

    #[test]
    fn a_transfer_row_keeps_the_user_and_progress_below_the_name() {
        let active = transfer_meta("Amy", "active", 20_000_000, 48_200_000, 900_000, "");
        assert!(active.starts_with("Amy · 900.0 kB/s · 20.0 MB of 48.2 MB"));
        let failed = transfer_meta("Amy", "failed", 0, 48_200_000, 0, "peer is offline");
        assert_eq!(failed, "Amy · failed · peer is offline");
        let queued = transfer_meta("Amy", "queued", 0, 8, 0, "queue 4");
        assert_eq!(queued, "Amy · queue 4");
    }

    #[test]
    fn a_folder_row_shows_the_name_and_the_quality() {
        assert_eq!(
            quality_note(320, 245),
            "320 kbps · 4:05",
            "quality and time read as one line"
        );
        assert_eq!(display_dir("@@abc\\Music\\Album"), "Music/Album");
        assert_eq!(
            search_note("Amy", "@@abc\\Music\\Album\\Song.flac", 320, 2, 1_200_000),
            "Amy · Album · 320k · 2 free · 1.2 MB/s"
        );
    }
}
