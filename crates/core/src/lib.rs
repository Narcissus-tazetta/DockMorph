use anyhow::{anyhow, bail, Context, Result};
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2::AllocAnyThread;
use objc2_app_kit::{NSBitmapImageRep, NSBitmapImageFileType, NSCompositingOperation, NSImage, NSRunningApplication, NSWorkspace, NSWorkspaceIconCreationOptions};
use block2::RcBlock;
use objc2_foundation::{NSDictionary, NSError, NSPoint, NSRect, NSSize, NSString, NSURL};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[macro_use]
pub mod lang;
mod dock_ax;
mod settings;
mod signing;
pub use lang::{tr, Language};
pub use settings::Settings;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    /// 本物のバンドル直下に Icon\r を付ける。複製を持たないので更新とのズレが起きない
    InPlace,
    /// 書き込めない本物のための代替。APFS クローンに Icon\r を付けて起動する
    Clone,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub mode: Mode,
    pub bundle_id: String,
    pub source_path: PathBuf,
    pub icon_path: PathBuf,
    pub fingerprint: String,
    /// Dock で画像を動かす(実験的)。オンのときだけある
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animation: Option<Animation>,
}

/// 本物のタイルは Dock がアイコンを固定してしまうので動かせない。代わりに、Dock のプラグインで自分のタイルを
/// 描き続ける起動用アプリを作ってピン留めする
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Animation {
    pub launcher_path: PathBuf,
    /// 本物がピン留めされていて、その位置を起動用アプリに置き換えた。オフにしたら本物を同じ位置に戻す
    pub replaced_pin: bool,
    /// 起動用アプリが本物の実行ファイルに exec する(Dock から開けばタイルが 1 つで済む)。false なら本物を別に開く
    /// (本物の起動中はタイルが 2 つ並ぶ)。データが保護されたアプリは exec すると自分のデータを読めなくなるので false
    #[serde(default)]
    pub direct: bool,
    /// 起動用アプリを作った時刻(UNIX 秒)。これより前に起動したプロセスは、このタイルには結び付いていない。
    /// ファイルの作成日時は ditto が雛形のものを引き継ぐので使えない
    #[serde(default)]
    pub created: u64,
    /// 本物が起動用アプリを通さずに開かれたら知らせる
    #[serde(default = "enabled")]
    pub auto_rejoin: bool,
    #[serde(default)]
    pub restart_on_split: bool,
}

fn enabled() -> bool {
    true
}

/// 動くタイルと、起動中の本物の関係
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileState {
    NotRunning,
    /// 起動用アプリから開かれていて、動くタイルがそのまま起動中のタイルになっている
    Joined,
    /// 本物のタイル(静止画)が別に出ている
    Split,
}

/// 起動用アプリが exec の前に立てる印(crates/app/launcher/main.swift と揃える)。値は exec したプロセスの pid
const LAUNCHER_ENV: &[u8] = b"\0DOCKMORPH_LAUNCHER_PID=";
const LAUNCHER_VERSION: &str = "Contents/Resources/dm-template";
/// refresh_launcher が書く Info.plist の中身を変えたら上げる。作成済みの起動用アプリが作り直される
const LAUNCHER_FORMAT: u32 = 2;

pub struct AnimationResult {
    pub entry: Entry,
    /// exec 方式をやめて本物を別に開く方式にした理由。黙って方式が変わらないよう呼び出し側に必ず見せる
    pub fallback_reason: Option<String>,
    /// Dock への置き方が頼まれたとおりにならなかったとき(末尾に置いた・Dock を再起動した)の説明
    pub pin_note: Option<String>,
}

impl Entry {
    pub fn display_name(&self) -> String {
        self.source_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.bundle_id.clone())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SyncResult {
    UpToDate(String),
    Recloned(String),
    Reapplied(String),
    /// 元アプリが移動されていたので bundle ID から探し直した
    Relocated(String, PathBuf),
    SkippedRunning(String),
    /// 元アプリの削除などで 1 件だけ失敗しても、他のエントリの同期は止めない
    Failed(String, String),
}

#[derive(Default)]
pub struct RemoveAll {
    /// (アプリ名, 理由)
    pub failed: Vec<(String, String)>,
    pub warnings: Vec<String>,
}

pub struct AddResult {
    pub entry: Entry,
    /// in-place を試みて失敗しクローンに切り替えた場合の理由。黙って方式が変わらないよう呼び出し側に必ず見せる
    pub fallback_reason: Option<String>,
}

const LSREGISTER: &str =
    "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    fn LSCopyDefaultHandlerForURLScheme(scheme: *const NSString) -> *mut NSString;
}

/// 起動用アプリが本物の代わりに受け持つ URL スキーム。リンクから開かれても起動用アプリを通るので、タイルが分かれず、
/// exec した本物に URL もそのまま届く(実測)。
/// 書類の種類(UTI)は受け持たない。既定を切り替えると macOS が「すべて〜で開きますか?」の確認を出すことがある(Scotch の .exe で実測)
#[derive(Debug, Clone, PartialEq, Eq)]
struct Scheme(String);

impl Scheme {
    fn default_handler(&self) -> Option<String> {
        let ptr = unsafe { LSCopyDefaultHandlerForURLScheme(&*NSString::from_str(&self.0)) };
        // Copy 規則で +1 の参照が返る
        unsafe { Retained::from_raw(ptr) }.map(|s| s.to_string())
    }

    /// bundle ID で指定する旧 API(LSSetDefault…)は、成功を返しながら何も変えないことがあった(VS Code の json で実測)。
    /// アプリの場所で指定する NSWorkspace の API を使う
    fn set_default_handler(&self, app: &Path) -> Result<()> {
        let ws = NSWorkspace::sharedWorkspace();
        let url = NSURL::fileURLWithPath(&NSString::from_str(&app.to_string_lossy()));
        let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
        let done = RcBlock::new(move |err: *mut NSError| {
            let message = unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string());
            // 受け手が時間切れで先に戻っていたら、届け先がないだけ
            let _ = tx.send(message);
        });
        ws.setDefaultApplicationAtURL_toOpenURLsWithScheme_completionHandler(&url, &NSString::from_str(&self.0), Some(&done));
        match rx.recv_timeout(std::time::Duration::from_secs(30)) {
            Ok(None) => Ok(()),
            Ok(Some(e)) => bail!("{}", l!("{}: の既定のアプリを切り替えられません ({}): {e}", "{}: cannot change the default app ({}): {e}", self.0, app.display())),
            Err(_) => bail!("{}", l!("{}: の既定のアプリの切り替えが終わりません ({})", "{}: changing the default app did not finish ({})", self.0, app.display())),
        }
    }

    fn handled_by(&self, bundle_id: &str) -> bool {
        self.default_handler().is_some_and(|h| h.eq_ignore_ascii_case(bundle_id))
    }
}

#[derive(Clone)]
pub struct DockMorph {
    home: PathBuf,
    launchers: PathBuf,
}

struct AppInfo {
    bundle_id: String,
    fingerprint: String,
}

/// entries.json の読み書きを GUI・CLI・自動同期の間で直列化する。flock はプロセスが落ちれば OS が外すので、残骸で詰まらない
struct Lock(fs::File);

/// `try_instance_lock` の結果。落とすまで他の GUI を起動させない
pub struct InstanceLock(#[allow(dead_code)] Lock);

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl DockMorph {
    /// DOCKMORPH_HOME は検証時に実環境の設定を汚さないための上書き口
    pub fn new() -> Result<Self> {
        Ok(match std::env::var_os("DOCKMORPH_HOME") {
            Some(p) => {
                let home = std::path::absolute(p)?;
                Self { launchers: home.join("Launchers"), home }
            }
            None => {
                let user = PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow!("{}", l!("HOME が未設定です", "HOME is not set")))?);
                // Raycast は ~/Library 配下のアプリを候補に出さない(実測)。Spotlight・Raycast から起動用アプリを
                // 開けるよう、アプリの置き場所として扱われる ~/Applications に置く
                Self { home: user.join("Library/Application Support/DockMorph"), launchers: user.join("Applications/DockMorph") }
            }
        })
    }

    /// 登録・画像・設定を置く場所
    pub fn home_dir(&self) -> &Path { &self.home }
    fn clones_dir(&self) -> PathBuf { self.home.join("Apps") }
    fn icons_dir(&self) -> PathBuf { self.home.join("Icons") }
    fn launchers_dir(&self) -> PathBuf { self.launchers.clone() }
    fn dock_backups_dir(&self) -> PathBuf { self.home.join("DockBackups") }
    pub fn entries_file(&self) -> PathBuf { self.home.join("entries.json") }
    /// 更新日時が、最後に Dock のアイコンの記憶を消した時刻
    fn dock_refreshed_marker(&self) -> PathBuf { self.home.join("dock-refreshed") }

    pub fn clone_path(&self, entry: &Entry) -> Result<PathBuf> {
        let name = entry.source_path.file_name().ok_or_else(|| anyhow!("{}", l!("不正なパス: {:?}", "Invalid path: {:?}", entry.source_path)))?;
        Ok(self.clones_dir().join(name))
    }

    /// 実際に起動されるバンドル(in-place なら本物、clone なら複製)
    pub fn target_path(&self, entry: &Entry) -> Result<PathBuf> {
        match entry.mode {
            Mode::InPlace => Ok(entry.source_path.clone()),
            Mode::Clone => self.clone_path(entry),
        }
    }

    fn lock(&self) -> Result<Lock> {
        self.lock_file(".lock")
    }

    /// Dock の設定・タイルのメニューを触る操作を、GUI の裏の掃除・ユーザーの操作・CLI の間で 1 つずつにする。
    /// メニュー操作が重なると、片方が開いたメニューをもう片方が閉じたり、別の項目を押したりする。
    /// entries のロックと両方取るときは、必ず entries のロックを先に取る(逆順で取る経路を作らない)
    fn dock_lock(&self) -> Result<Lock> {
        self.lock_file(".dock-lock")
    }

    fn lock_file(&self, name: &str) -> Result<Lock> {
        fs::create_dir_all(&self.home)?;
        let f = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.home.join(name))
            .with_context(|| l!("ロックファイルを開けません: {}", "Cannot open the lock file: {}", self.home.display()))?;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            bail!("{}", l!("ロックを取れません: {}", "Cannot take the lock: {}", std::io::Error::last_os_error()));
        }
        Ok(Lock(f))
    }

    /// GUI を 1 つだけ動かすためのロック。持っている間は他の GUI が取れない(None)。
    /// 2 つ動くと、2 秒ごとの監視・同期・まとめ直しが重なって同じアプリを二重に開き直しかねない
    pub fn try_instance_lock(&self) -> Result<Option<InstanceLock>> {
        fs::create_dir_all(&self.home)?;
        let f = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.home.join(".instance-lock"))
            .with_context(|| l!("ロックファイルを開けません: {}", "Cannot open the lock file: {}", self.home.display()))?;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(InstanceLock(Lock(f))));
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(None);
        }
        bail!("{}", l!("ロックを取れません: {}", "Cannot take the lock: {}", e));
    }

    /// 書き込みは一時ファイル + rename で原子的に行うので、読むだけならロックは要らない
    pub fn load_entries(&self) -> Result<Vec<Entry>> {
        let f = self.entries_file();
        let bytes = match fs::read(&f) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e).with_context(|| l!("読めません: {}", "Cannot read: {}", f.display())),
        };
        serde_json::from_slice(&bytes).with_context(|| l!("壊れています: {}", "Corrupted: {}", f.display()))
    }

    fn save_entries(&self, entries: &[Entry]) -> Result<()> {
        let tmp = self.home.join("entries.json.tmp");
        let f = fs::File::create(&tmp)?;
        serde_json::to_writer_pretty(&f, entries)?;
        // 電源断で中身が空の entries.json に置き換わると、付けたアイコンを remove で戻せなくなる
        f.sync_all()?;
        fs::rename(tmp, self.entries_file())?;
        Ok(())
    }

    // 更新検知は版数と実行ファイルの mtime で行う。Sparkle 等は差し替え時に両方か片方を必ず変える
    fn app_info(app: &Path) -> Result<AppInfo> {
        let plist_path = app.join("Contents/Info.plist");
        let info = plist::Value::from_file(&plist_path)
            .with_context(|| l!("アプリとして読めません: {}", "Cannot read as an app: {}", app.display()))?;
        let d = info.as_dictionary().ok_or_else(|| anyhow!("{}", l!("Info.plist が辞書ではありません: {}", "Info.plist is not a dictionary: {}", plist_path.display())))?;
        let s = |k: &str| d.get(k).and_then(|v| v.as_string()).unwrap_or("").to_string();
        let bundle_id = s("CFBundleIdentifier");
        if bundle_id.is_empty() {
            bail!("{}", l!("CFBundleIdentifier がありません: {}", "CFBundleIdentifier is missing: {}", app.display()));
        }
        if !Self::single_component(&bundle_id) {
            bail!("{}", l!("CFBundleIdentifier が不正です: {}", "CFBundleIdentifier is invalid: {}", app.display()));
        }
        let exec = s("CFBundleExecutable");
        if !Self::single_component(&exec) {
            bail!("{}", l!("CFBundleExecutable が不正です: {}", "CFBundleExecutable is invalid: {}", app.display()));
        }
        let executable = app.join("Contents/MacOS").join(&exec);
        let metadata = fs::metadata(&executable)
            .with_context(|| l!("実行ファイルが見つかりません: {}", "Executable not found: {}", executable.display()))?;
        if !metadata.is_file() {
            bail!("{}", l!("実行ファイルが通常ファイルではありません: {}", "The executable is not a regular file: {}", executable.display()));
        }
        let mtime = metadata.modified()?
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        Ok(AppInfo { bundle_id, fingerprint: format!("{}|{}|{}", s("CFBundleShortVersionString"), s("CFBundleVersion"), mtime) })
    }

    fn single_component(value: &str) -> bool {
        let mut parts = Path::new(value).components();
        !value.contains('/') && !value.contains('\0')
            && matches!(parts.next(), Some(std::path::Component::Normal(_)))
            && parts.next().is_none()
    }

    fn registered_app_info(app: &Path, bundle_id: &str) -> Result<AppInfo> {
        let info = Self::app_info(app)?;
        if info.bundle_id != bundle_id {
            bail!("{}", l!("登録と異なるアプリです: {} (登録: {bundle_id}, 実際: {})", "This is a different app from the registered one: {} (registered: {bundle_id}, actual: {})", app.display(), info.bundle_id));
        }
        Ok(info)
    }

    /// 自分の複製は LaunchServices に同じ bundle ID の別候補として登録されているので、本物を探すときは除外する
    fn locate_app(&self, bundle_id: &str) -> Option<PathBuf> {
        let url = NSWorkspace::sharedWorkspace().URLForApplicationWithBundleIdentifier(&NSString::from_str(bundle_id))?;
        let path = PathBuf::from(url.path()?.to_string());
        (!path.starts_with(self.clones_dir()) && path.join("Contents/Info.plist").exists())
            .then_some(path)
    }

    /// 起動中のアプリを bundle ID で絞ってから場所で照合する。全アプリを走査すると、2 秒ごとの監視のたびに
    /// アプリごとの LaunchServices への XPC(bundleURL・processIdentifier)と canonicalize が走り、メインスレッドが
    /// 止まる(実測)。GUI のプロセスでは runningApplications が監視のたびに新しいオブジェクトを返すので、結果を覚えても効かない(実測)
    fn running_app(bundle_id: &str, bundle: &Path) -> Option<Retained<NSRunningApplication>> {
        let bundle = bundle.canonicalize().ok()?;
        NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(bundle_id)).iter().find(|a| {
            a.bundleURL().and_then(|u| u.path()).is_some_and(|p| {
                Path::new(&p.to_string()).canonicalize().ok().as_deref() == Some(bundle.as_path())
            })
        })
    }

    pub fn is_running(bundle_id: &str, bundle: &Path) -> bool {
        Self::running_app(bundle_id, bundle).is_some()
    }

    pub fn running_process(&self, entry: &Entry) -> Option<(i32, (u64, u64))> {
        let pid = Self::running_app(&entry.bundle_id, &self.target_path(entry).ok()?)?.processIdentifier();
        Some((pid, Self::process_start(pid)?))
    }

    fn process_start(pid: i32) -> Option<(u64, u64)> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
        (n == size).then_some((info.pbi_start_tvsec, info.pbi_start_tvusec))
    }

    /// 引数と環境変数の領域をそのまま探す。アプリが argv を書き換えていても位置に頼らずに済む。
    /// 印は子プロセスにも引き継がれる。アプリが自分を起動し直した新しいプロセス(更新後の再起動など)は本物のタイルに
    /// 出るので、印の pid が自分のものと一致するときだけ「起動用アプリが exec したプロセス」と見なす
    fn launched_by_launcher(pid: i32) -> bool {
        Self::has_process_marker(pid, LAUNCHER_ENV)
    }

    pub fn startup_icon_guard(pid: i32) -> bool {
        Self::has_process_marker(pid, b"DOCKMORPH_ICON_GUARD_PID=")
    }

    fn has_process_marker(pid: i32, marker: &[u8]) -> bool {
        Self::process_marker(pid, marker).unwrap_or(false)
    }

    fn process_marker(pid: i32, marker: &[u8]) -> Option<bool> {
        let mut argmax: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        if unsafe { libc::sysctl(mib.as_mut_ptr(), 2, (&raw mut argmax).cast(), &mut len, std::ptr::null_mut(), 0) } != 0 {
            return None;
        }
        let mut buf = vec![0u8; argmax as usize];
        let mut len = buf.len();
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) } != 0 {
            return None;
        }
        let area = &buf[..len];
        let own = pid.to_string();
        Some(area.windows(marker.len()).position(|w| w == marker).is_some_and(|at| {
            area[at + marker.len()..].split(|b| *b == 0).next() == Some(own.as_bytes())
        }))
    }

    /// bundle_id 以外の登録に、動くタイルにまとまって起動中のものがあるか。Dock を再起動するとそれらが分かれる
    fn others_joined(&self, bundle_id: &str) -> Result<bool> {
        Ok(self.load_entries()?.iter().any(|e| e.bundle_id != bundle_id && self.tile_state(e) == Some(TileState::Joined)))
    }

    /// 動くタイルにまとめる方式のアプリの、起動していない本物のタイルが Dock に残っていたら消す。消した登録の名前を返す。
    /// 本物が起動用アプリを通さずに動くと(直接開かれた・Dock の再起動で分かれた)、Dock は終了後も本物を
    /// 「最近使ったアプリ」に残す。動くタイルの横に同じアプリが並び、そこから開くとまた本物が直接開く
    pub fn clear_leftover_tiles(&self) -> Result<Vec<String>> {
        // 許可がないことは画面の「アクセシビリティの許可がありません」で伝えている
        if !dock_ax::trusted() {
            return Ok(vec![]);
        }
        let _dock = self.dock_lock()?;
        let Some(pid) = Self::dock_pid() else { return Ok(vec![]) };
        let mut cleared = vec![];
        for entry in self.load_entries()? {
            if !entry.animation.as_ref().is_some_and(|a| a.direct) {
                continue;
            }
            let target = self.target_path(&entry)?;
            if !target.exists() || !dock_ax::has_idle(pid, &target)? {
                continue;
            }
            // ユーザーが自分でピン留めした本物は残す
            let (_, mut dock) = Self::read_dock()?;
            if Self::pinned_urls(&mut dock)?.contains(&Self::file_url(&target)?) {
                continue;
            }
            if dock_ax::remove_idle(pid, &target)? {
                cleared.push(entry.display_name());
            }
        }
        Ok(cleared)
    }

    fn pinned_urls(dock: &mut plist::Value) -> Result<Vec<String>> {
        Ok(Self::persistent_apps(dock)?
            .iter()
            .filter_map(|t| {
                t.as_dictionary()?.get("tile-data")?.as_dictionary()?.get("file-data")?.as_dictionary()?
                    .get("_CFURLString")?.as_string().map(str::to_string)
            })
            .collect())
    }

    fn dock_start() -> Option<(u64, u64)> {
        Self::process_start(Self::running_app("com.apple.dock", Path::new(dock_ax::DOCK_APP))?.processIdentifier())
    }

    /// Dock で動かしていない登録は None。
    /// Dock は起動したアプリを、起動した時点のバンドル(起動用アプリ)のタイルに結び付ける。exec 後のプロセスは
    /// LaunchServices 上は本物なので、Dock が再起動すると本物のタイルとして並べ直され、動くタイルから外れる(実測)。
    /// だから「今の起動用アプリから開かれた」かつ「今の Dock より後に起動した」ときだけ 1 つにまとまっている
    pub fn accessibility_trusted() -> bool {
        dock_ax::trusted()
    }

    /// 許可ダイアログを出し、システム設定のアクセシビリティを開く
    pub fn request_accessibility() -> bool {
        let trusted = dock_ax::request_trust();
        if !trusted {
            let _ = std::process::Command::new("/usr/bin/open").arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility").status();
        }
        trusted
    }

    pub fn tile_state(&self, entry: &Entry) -> Option<TileState> {
        let anim = entry.animation.as_ref()?;
        let target = self.target_path(entry).ok()?;
        let Some(app) = Self::running_app(&entry.bundle_id, &target) else { return Some(TileState::NotRunning) };
        if !anim.direct {
            return Some(TileState::Split);
        }
        let pid = app.processIdentifier();
        // 起動用アプリを作り直す(オフ→オン)と、前の起動用アプリのタイルに結び付いていたプロセスは新しいタイルに移らない(実測)
        let joined = Self::launched_by_launcher(pid)
            && matches!(
                (Self::process_start(pid), Self::dock_start()),
                (Some(app), Some(dock)) if app >= dock && app.0 >= anim.created
            );
        Some(if joined { TileState::Joined } else { TileState::Split })
    }

    /// 本物が起動用アプリを通さずに開かれて、まだ起動した直後なら、そのプロセスを返す。
    /// 自動で開き直してよいのは起動直後だけ。Dock の再起動で分かれた場合など、使っている最中のアプリは対象にしない
    pub fn just_launched_outside(&self, entry: &Entry) -> Option<(i32, (u64, u64))> {
        const FRESH_SECS: u64 = 20;
        entry.animation.as_ref().filter(|a| a.direct && (a.auto_rejoin || a.restart_on_split))?;
        let pid = Self::running_app(&entry.bundle_id, &self.target_path(entry).ok()?)?.processIdentifier();
        let started = Self::process_start(pid)?;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
        (now.saturating_sub(started.0) <= FRESH_SECS && Self::process_marker(pid, LAUNCHER_ENV) == Some(false)).then_some((pid, started))
    }

    pub fn set_auto_rejoin(&self, bundle_id: &str, on: bool) -> Result<()> {
        self.update_animation(bundle_id, |anim| anim.auto_rejoin = on)
    }

    pub fn set_restart_on_split(&self, bundle_id: &str, on: bool) -> Result<()> {
        self.update_animation(bundle_id, |anim| anim.restart_on_split = on)
    }

    fn update_animation(&self, bundle_id: &str, update: impl FnOnce(&mut Animation)) -> Result<()> {
        let _lock = self.lock()?;
        let mut entries = self.load_entries()?;
        let entry = entries.iter_mut().find(|e| e.bundle_id == bundle_id).ok_or_else(|| anyhow!("{}", l!("未登録です: {bundle_id}", "Not registered: {bundle_id}")))?;
        let anim = entry.animation.as_mut().ok_or_else(|| anyhow!("{}", l!("Dock で動かす設定になっていません: {bundle_id}", "Animation in the Dock is not enabled: {bundle_id}")))?;
        update(anim);
        self.save_entries(&entries)
    }

    /// 分かれたタイルを 1 つに戻す。起動中のプロセスを後から動くタイルに結び付ける方法はないので、アプリを終了して
    /// 起動用アプリから開き直す
    pub fn rejoin(&self, bundle_id: &str) -> Result<()> {
        self.rejoin_process(bundle_id, None)
    }

    pub fn rejoin_if_recently_launched(&self, bundle_id: &str, pid: i32, started: (u64, u64)) -> Result<()> {
        self.rejoin_process(bundle_id, Some((pid, started)))
    }

    fn rejoin_process(&self, bundle_id: &str, expected: Option<(i32, (u64, u64))>) -> Result<()> {
        let entries = self.load_entries()?;
        let entry = entries.iter().find(|e| e.bundle_id == bundle_id).ok_or_else(|| anyhow!("{}", l!("未登録です: {bundle_id}", "Not registered: {bundle_id}")))?;
        let anim = entry.animation.as_ref().ok_or_else(|| anyhow!("{}", l!("Dock で動かす設定になっていません: {}", "Animation in the Dock is not enabled: {}", entry.display_name())))?;
        if !anim.direct {
            bail!("{}", l!("このアプリは本物を別に開く方式なので、タイルを 1 つにまとめられません: {}", "This app opens the real app separately, so its tiles cannot be merged into one: {}", entry.display_name()));
        }
        let target = self.target_path(entry)?;
        Self::registered_app_info(&target, bundle_id)?;
        Self::registered_app_info(&anim.launcher_path, &Self::launcher_id(bundle_id))?;
        if expected.is_some() {
            Self::run(Command::new("/usr/bin/codesign").arg("--verify").arg(&anim.launcher_path))?;
        }
        let running = Self::running_app(bundle_id, &target);
        if expected.is_some_and(|process @ (pid, _)| {
            !anim.restart_on_split
                || pid == std::process::id() as i32
                || running.as_ref().map(|app| app.processIdentifier()) != Some(pid)
                || self.just_launched_outside(entry) != Some(process)
        }) {
            bail!("{}", tr("自動で開き直す条件を満たさなくなったため、終了しませんでした", "DockMorph no longer meets the conditions to reopen the app, so it did not quit it"));
        }
        if let Some(app) = running {
            let pid = app.processIdentifier();
            if !app.terminate() {
                bail!("{}", l!("アプリに終了を頼めません: {}", "Cannot ask the app to quit: {}", entry.display_name()));
            }
            // runningApplications は実行ループが回らないと更新されないので、プロセスの有無を直接見る
            let exited = (0..100).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(200));
                (unsafe { libc::kill(pid, 0) }) != 0
            });
            if !exited {
                bail!("{}", l!("{} が終了しませんでした(保存の確認などが出ていないか見てください)。終了したあと、動くタイルか起動用アプリから開き直すと 1 つにまとまります", "{} did not quit (check for a save prompt). Once it quits, open it from the animated tile or the launcher app to get a single tile", entry.display_name()));
            }
            // 終了した直後は LaunchServices に前のプロセスの登録が残っていて、同じタイルに結び付かないことを避ける
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        Self::run(Command::new("/usr/bin/open").arg(&anim.launcher_path))?;
        // 呼び出し元が状態を読み直す前に、開き直したプロセスが立ち上がるのを待つ。runningApplications は実行ループの
        // 外では更新されないので、実行ファイルのプロセスを直接探す
        let executable = Self::executable(&target)?;
        let start = std::time::Instant::now();
        loop {
            let pids = Self::pids_running(&executable);
            if !pids.is_empty() {
                if expected.is_some() && !pids.into_iter().any(Self::launched_by_launcher) {
                    bail!("{}", tr("アプリは開き直されましたが、動くタイルにまとまりませんでした", "The app reopened, but did not rejoin the animated tile"));
                }
                return Ok(());
            }
            if start.elapsed() > std::time::Duration::from_secs(15) {
                bail!("{}", l!("{} を開き直しましたが、15 秒たっても起動しません", "{} was reopened but has not started after 15 seconds", entry.display_name()));
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }

    fn executable(app: &Path) -> Result<PathBuf> {
        let info = plist::Value::from_file(app.join("Contents/Info.plist"))
            .with_context(|| l!("アプリとして読めません: {}", "Cannot read as an app: {}", app.display()))?;
        let exec = info.as_dictionary().and_then(|d| d.get("CFBundleExecutable")).and_then(|v| v.as_string())
            .ok_or_else(|| anyhow!("{}", l!("CFBundleExecutable がありません: {}", "CFBundleExecutable is missing: {}", app.display())))?;
        // proc_pidpath はシンボリックリンクを解決したパスを返す
        Ok(app.join("Contents/MacOS").join(exec).canonicalize()?)
    }

    /// 同梱の雛形が新しくなったら、作成済みの起動用アプリの実行ファイルとプラグインを入れ替える。入れ替えた登録の名前を返す。
    /// プラグインは Dock が読み込んでいるので、上書きではなく別の実体に差し替える(Dock は再起動まで前のものを使い続ける)
    pub fn upgrade_launchers(&self, template: &Path) -> Result<Vec<String>> {
        const PARTS: [&str; 3] = ["Contents/MacOS/DMLauncher", "Contents/PlugIns/DMAnimTile.docktileplugin", "Contents/Resources/DMIconGuard"];
        let version = Self::launcher_version(template)?;
        let _lock = self.lock()?;
        let mut upgraded = vec![];
        for entry in self.load_entries()? {
            let Some(anim) = &entry.animation else { continue };
            if !anim.launcher_path.join("Contents/Info.plist").exists() {
                continue; // sync が報告する
            }
            match fs::read(anim.launcher_path.join(LAUNCHER_VERSION)) {
                Ok(v) if v == version => continue,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| l!("読めません: {}", "Cannot read: {}", anim.launcher_path.display())),
            }
            for rel in PARTS {
                let (from, to) = (template.join(rel), anim.launcher_path.join(rel));
                let tmp = to.with_extension("dm-new");
                if tmp.exists() {
                    fs::remove_dir_all(&tmp).or_else(|_| fs::remove_file(&tmp))?;
                }
                Self::run(Command::new("/usr/bin/ditto").arg(&from).arg(&tmp))?;
                if to.is_dir() {
                    fs::remove_dir_all(&to)?;
                }
                fs::rename(&tmp, &to).with_context(|| l!("起動用アプリを更新できません: {}", "Cannot update the launcher app: {}", to.display()))?;
            }
            // 版の印は署名の対象なので、署名し直す refresh_launcher より前に書く
            fs::write(anim.launcher_path.join(LAUNCHER_VERSION), &version)?;
            if let Err(e) = self.refresh_launcher(&entry, &anim.launcher_path, anim.direct) {
                // 署名まで終わっていないものを「入れ替え済み」と見なさないよう、次回やり直させる
                if let Err(rm) = fs::remove_file(anim.launcher_path.join(LAUNCHER_VERSION)) {
                    eprintln!("Cleanup failed ({}): {rm}", anim.launcher_path.display());
                }
                return Err(e);
            }
            upgraded.push(entry.display_name());
        }
        Ok(upgraded)
    }

    /// 起動用アプリの版。署名し直すと実行ファイルの中身が変わるので、中身ではなく雛形に付けた版の印に、
    /// コアが書く Info.plist の形式の版を足したもので比べる。どちらかが変われば作成済みの起動用アプリを作り直す
    fn launcher_version(template: &Path) -> Result<Vec<u8>> {
        let mut version = fs::read(template.join(LAUNCHER_VERSION))
            .with_context(|| l!("起動用アプリの雛形が見つかりません: {}", "Launcher app template not found: {}", template.display()))?;
        version.extend_from_slice(format!("launcher-format {LAUNCHER_FORMAT}\n").as_bytes());
        Ok(version)
    }

    /// Dock はアイコンを自分のキャッシュ(iconcache)に覚えていて、Icon\r を書き換えても、Dock やアプリを再起動しても
    /// 描き直さないことがある(実測)。古いままになるのは、付けた時点で Dock にタイルがあった場合:
    /// ピン留めされている、または付ける前から起動している。最後に Dock を更新した後に付けたものだけが対象
    pub fn dock_stale(&self, entries: &[Entry]) -> Vec<bool> {
        let pinned: Vec<String> = match Self::read_dock() {
            Ok((_, mut dock)) => Self::pinned_urls(&mut dock).unwrap_or_default(),
            Err(e) => {
                eprintln!("Cannot read the Dock's pinned apps: {e:#}");
                vec![]
            }
        };
        let refreshed = fs::metadata(self.dock_refreshed_marker()).and_then(|m| m.modified()).ok();
        entries
            .iter()
            .map(|entry| {
                let Ok(target) = self.target_path(entry) else { return false };
                let Ok(applied) = fs::metadata(target.join("Icon\r")).and_then(|m| m.modified()) else { return false };
                if refreshed.is_some_and(|r| r >= applied) {
                    return false;
                }
                let is_pinned = Self::file_url(&target).is_ok_and(|u| pinned.contains(&u));
                let running_since_before = Self::running_app(&entry.bundle_id, &target).and_then(|a| a.launchDate()).is_some_and(|launched| {
                    let applied = applied.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.);
                    launched.timeIntervalSince1970() < applied
                });
                // 動くタイルにまとまって起動中なら、起動中のタイルは起動用アプリのものなので本物の古いアイコンは Dock に出ない。
                // ここで更新を促すと、Dock の再起動でそのタイル自身を分けさせることになる
                let running_stale = running_since_before && self.tile_state(entry) != Some(TileState::Joined);
                is_pinned || running_stale
            })
            .collect()
    }

    /// Dock のアイコンの記憶(iconcache)を消して Dock を再起動する。アプリは終了させない。
    /// Dock の再起動だけでは記憶が残って古いアイコンのままだった(実測)
    pub fn refresh_dock(&self) -> Result<()> {
        let _lock = self.lock()?;
        let _dock = self.dock_lock()?;
        let cache = Self::dock_icon_cache()?;
        Self::wait_dock_settled();
        match fs::remove_file(&cache) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| l!("Dock のアイコンの記憶を消せません: {}", "Cannot clear the Dock's icon cache: {}", cache.display())),
        }
        Self::restart_dock()?;
        fs::write(self.dock_refreshed_marker(), b"")?;
        Ok(())
    }

    /// LaunchServices に残った登録が、bundle ID からの検索で消えたパスを返さないようにする。
    /// 公開 API に登録解除がないので lsregister を使う。無くても致命的ではないので記録だけ残す
    fn unregister(path: &Path) {
        match Command::new(LSREGISTER).arg("-u").arg(path).status() {
            Ok(s) if s.success() => {}
            Ok(s) => eprintln!("lsregister -u failed ({s}): {}", path.display()),
            Err(e) => eprintln!("Cannot run lsregister: {e}"),
        }
    }

    fn dock_icon_cache() -> Result<PathBuf> {
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        let n = unsafe { libc::confstr(libc::_CS_DARWIN_USER_CACHE_DIR, buf.as_mut_ptr().cast(), buf.len()) };
        if n == 0 || n > buf.len() {
            bail!("{}", l!("ユーザーのキャッシュの場所が分かりません: {}", "Cannot locate the user cache directory: {}", std::io::Error::last_os_error()));
        }
        buf.truncate(n - 1);
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(&buf)).join("com.apple.dock.iconcache"))
    }

    fn load_image(icon: &Path) -> Result<Retained<NSImage>> {
        let path = NSString::from_str(&icon.to_string_lossy());
        let image = NSImage::initWithContentsOfFile(NSImage::alloc(), &path)
            .ok_or_else(|| anyhow!("{}", l!("画像として読めません: {}", "Cannot read as an image: {}", icon.display())))?;
        // 中身が空のファイルや壊れた画像でも NSImage 自体は作れてしまう
        if image.representations().is_empty() {
            bail!("{}", l!("画像として読めません: {}", "Cannot read as an image: {}", icon.display()));
        }
        Ok(image)
    }

    fn make_clone(source: &Path, dest: &Path, icon: &Path) -> Result<()> {
        let parent = dest.parent().ok_or_else(|| anyhow!("{}", l!("親ディレクトリがありません", "There is no parent directory")))?;
        fs::create_dir_all(parent)?;
        let (staged, reservation) = Self::create_unique_file(parent, ".dockmorph-clone", "app")?;
        drop(reservation);
        fs::remove_file(&staged)?;
        let result = (|| {
            let source_c = CString::new(source.as_os_str().as_bytes())?;
            let staged_c = CString::new(staged.as_os_str().as_bytes())?;
            if unsafe { libc::clonefile(source_c.as_ptr(), staged_c.as_ptr(), 0) } != 0 {
                bail!("{}", l!("クローン失敗 ({}): {} → {}", "Clone failed ({}): {} → {}", std::io::Error::last_os_error(), source.display(), dest.display()));
            }
            Self::apply_icon(icon, &staged)?;
            if dest.exists() {
                // 作成やアイコン設定の失敗で、動いていた旧クローンまで失わないよう最後に原子的に交換する。
                let dest_c = CString::new(dest.as_os_str().as_bytes())?;
                if unsafe { libc::renamex_np(staged_c.as_ptr(), dest_c.as_ptr(), libc::RENAME_SWAP) } != 0 {
                    return Err(std::io::Error::last_os_error()).context(tr("クローンを入れ替えられません", "Cannot swap in the clone"));
                }
            } else {
                fs::rename(&staged, dest)?;
            }
            Ok(())
        })();
        if staged.exists() {
            if let Err(e) = fs::remove_dir_all(&staged) {
                eprintln!("Cannot remove the clone's temporary file ({}): {e}", staged.display());
            }
        }
        result
    }

    /// 正方形でない画像は、そのまま渡すと正方形に引き伸ばされる。縦横比を保って透明な正方形の中央に置く
    fn squared(image: Retained<NSImage>) -> Retained<NSImage> {
        let size = image.size();
        if (size.width - size.height).abs() < 0.5 || size.width <= 0. || size.height <= 0. {
            return image;
        }
        let side = size.width.max(size.height);
        let origin = NSPoint::new((side - size.width) / 2., (side - size.height) / 2.);
        // 描画は setIcon が書き出すときに遅延して呼ばれるので、元画像をブロックに持たせる
        let handler = block2::RcBlock::new(move |_: NSRect| {
            image.drawInRect_fromRect_operation_fraction(NSRect::new(origin, size), NSRect::ZERO, NSCompositingOperation::SourceOver, 1.0);
            Bool::YES
        });
        NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(side, side), false, &handler)
    }

    fn apply_icon(icon: &Path, app: &Path) -> Result<()> {
        let image = Self::squared(Self::load_image(icon)?);
        let ok = NSWorkspace::sharedWorkspace().setIcon_forFile_options(
            Some(&image),
            &NSString::from_str(&app.to_string_lossy()),
            NSWorkspaceIconCreationOptions::empty(),
        );
        if !ok {
            bail!("{}", l!("アイコン設定に失敗 (書き込み権限または App Management の許可が必要な可能性): {}", "Failed to set the icon (write permission or App Management permission may be required): {}", app.display()));
        }
        // setIcon が true を返しても、Finder が読むフラグが立っていなければ表示されない
        if !Self::has_custom_icon(app) {
            // 中途半端な Icon\r を残すと、次回 add の「既にカスタムアイコンあり」判定に引っかかる
            if let Err(e) = Self::clear_icon(app) {
                eprintln!("Cleanup failed: {e:#}");
            }
            bail!("{}", l!("アイコンを書き込んだのにカスタムアイコンとして認識されていません: {}", "The icon was written but is not recognized as a custom icon: {}", app.display()));
        }
        Ok(())
    }

    fn clear_icon(app: &Path) -> Result<()> {
        let ok = NSWorkspace::sharedWorkspace().setIcon_forFile_options(
            None,
            &NSString::from_str(&app.to_string_lossy()),
            NSWorkspaceIconCreationOptions::empty(),
        );
        if !ok {
            bail!("{}", l!("アイコンの解除に失敗: {}", "Failed to remove the icon: {}", app.display()));
        }
        Ok(())
    }

    /// 追加画面のプレビュー用に、アプリが今 OS に見せているアイコンを 256px の PNG にする。
    /// 登録済みのアプリなら付けたカスタム画像が返る
    pub fn app_icon_png(app: &Path) -> Result<Vec<u8>> {
        let side = 256.;
        let source = NSWorkspace::sharedWorkspace().iconForFile(&NSString::from_str(&app.to_string_lossy()));
        // TIFFRepresentation は全解像度を含み、そのまま読むと最小の 16px が先頭に来ることがある。1 枚に描き直してから書き出す
        let handler = RcBlock::new(move |_: NSRect| {
            source.drawInRect_fromRect_operation_fraction(
                NSRect::new(NSPoint::ZERO, NSSize::new(side, side)),
                NSRect::ZERO,
                NSCompositingOperation::SourceOver,
                1.0,
            );
            Bool::YES
        });
        let flat = NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(side, side), false, &handler);
        let tiff = flat.TIFFRepresentation().ok_or_else(|| anyhow!("{}", l!("アイコンを書き出せません: {}", "Cannot export the icon: {}", app.display())))?;
        let rep = NSBitmapImageRep::imageRepWithData(&tiff).ok_or_else(|| anyhow!("{}", l!("アイコンを読み直せません: {}", "Cannot reload the icon: {}", app.display())))?;
        let png = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) }
            .ok_or_else(|| anyhow!("{}", l!("アイコンを PNG にできません: {}", "Cannot convert the icon to PNG: {}", app.display())))?;
        Ok(png.to_vec())
    }

    /// FinderInfo の kHasCustomIcon ビット(8バイト目の 0x04)。アプリ更新でバンドルが差し替わると消える
    pub fn has_custom_icon(app: &Path) -> bool {
        let Ok(p) = CString::new(app.as_os_str().as_bytes()) else { return false };
        let mut info = [0u8; 32];
        let n = unsafe {
            libc::getxattr(p.as_ptr(), c"com.apple.FinderInfo".as_ptr(), info.as_mut_ptr().cast(), 32, 0, 0)
        };
        n == 32 && info[8] & 0x04 != 0
    }

    pub fn add(&self, source: &Path, image: &Path, force_clone: bool) -> Result<AddResult> {
        let _lock = self.lock()?;
        let mut entries = self.load_entries()?;
        let source = source.canonicalize().with_context(|| l!("アプリのパスを解決できません: {}", "Cannot resolve the app path: {}", source.display()))?;
        let source = source.as_path();
        let info = Self::app_info(source)?;
        if entries.iter().any(|e| e.bundle_id == info.bundle_id) {
            bail!("{}", l!("登録済みです: {} (画像を変えるなら set-image か、画面の「画像を変更」を使ってください)", "Already registered: {} (to change the image, use set-image or \"Change Image\" in the app)", info.bundle_id));
        }
        // 何かを書き換える前に検証する。途中で失敗して孤立したファイルを残さないため
        Self::load_image(image)?;
        if !force_clone && Self::has_custom_icon(source) {
            // 既存のカスタムアイコンを黙って上書きすると remove で元に戻せなくなる
            bail!("{}", l!("既にカスタムアイコンが設定されています。Finder の「情報を見る」で外してから追加してください: {}", "A custom icon is already set. Remove it with Get Info in Finder, then add the app: {}", source.display()));
        }

        let stored = self.store_image(&info.bundle_id, image)?;

        let mut entry = Entry {
            mode: if force_clone { Mode::Clone } else { Mode::InPlace },
            bundle_id: info.bundle_id,
            source_path: source.to_path_buf(),
            icon_path: stored.clone(),
            fingerprint: info.fingerprint,
            animation: None,
        };
        let result = (|| {
            let mut fallback_reason = None;
            if entry.mode == Mode::InPlace {
                if let Err(e) = Self::apply_icon(&stored, source) {
                    fallback_reason = Some(format!("{e:#}"));
                    entry.mode = Mode::Clone;
                }
            }
            if entry.mode == Mode::Clone {
                let clone = self.clone_path(&entry)?;
                // 複製はファイル名で置くので、同名の別アプリの複製を消して作り直してしまわないよう止める
                if let Some(other) = entries.iter().find(|e| e.mode == Mode::Clone && self.clone_path(e).ok().as_ref() == Some(&clone)) {
                    bail!("{}", l!("同じ名前のアプリ ({}) がクローン方式で登録済みです: {}", "An app with the same name ({}) is already registered with the clone method: {}", other.bundle_id, clone.display()));
                }
                if clone.try_exists()? {
                    bail!("{}", l!("複製の作成先に未登録のファイルがあります。別の場所へ移してから再試行してください: {}", "The clone destination contains an unregistered file. Move it elsewhere and retry: {}", clone.display()));
                }
                Self::make_clone(source, &clone, &stored)?;
            }
            entries.push(entry.clone());
            if let Err(e) = self.save_entries(&entries) {
                self.undo(&entry);
                return Err(e);
            }
            Ok(fallback_reason)
        })();
        match result {
            Ok(fallback_reason) => Ok(AddResult { entry, fallback_reason }),
            Err(e) => {
                if let Err(rm) = fs::remove_file(&stored) {
                    eprintln!("Cleanup failed ({}): {rm}", stored.display());
                }
                Err(e)
            }
        }
    }

    /// 差し替えのたびに別名で保存する。同じパスに上書きすると、GUI がパスをキーに持つ画像キャッシュで古い画像を出し続ける
    fn store_image(&self, bundle_id: &str, image: &Path) -> Result<PathBuf> {
        if !Self::single_component(bundle_id) {
            bail!("{}", l!("CFBundleIdentifier が不正です", "CFBundleIdentifier is invalid"));
        }
        fs::create_dir_all(self.icons_dir())?;
        let ext = image.extension().and_then(|e| e.to_str()).unwrap_or("png").to_lowercase();
        let (stored, mut output) = Self::create_unique_file(&self.icons_dir(), bundle_id, &ext)?;
        let result: Result<()> = (|| {
            let mut input = fs::File::open(image)?;
            std::io::copy(&mut input, &mut output)?;
            output.sync_all()?;
            Ok(())
        })();
        if let Err(e) = result {
            if let Err(rm) = fs::remove_file(&stored) {
                eprintln!("Cleanup failed ({}): {rm}", stored.display());
            }
            return Err(e).with_context(|| l!("画像をコピーできません: {}", "Cannot copy the image: {}", image.display()));
        }
        Ok(stored)
    }

    fn create_unique_file(dir: &Path, prefix: &str, ext: &str) -> Result<(PathBuf, fs::File)> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
        let mut sequence = 0u64;
        loop {
            let path = dir.join(format!("{prefix}.{stamp}.{sequence:020}.{ext}"));
            match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((path, file)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => sequence += 1,
                Err(e) => return Err(e).with_context(|| l!("作成できません: {}", "Cannot create: {}", path.display())),
            }
        }
    }

    /// 登録済みのアプリの画像だけを差し替える。登録を外して付け直すと、元のアイコンに戻る瞬間ができて Dock がそれを拾いうる
    pub fn change_image(&self, bundle_id: &str, image: &Path) -> Result<Entry> {
        let _lock = self.lock()?;
        let mut entries = self.load_entries()?;
        let i = entries.iter().position(|e| e.bundle_id == bundle_id).ok_or_else(|| anyhow!("{}", l!("未登録です: {bundle_id}", "Not registered: {bundle_id}")))?;
        let target = self.target_path(&entries[i])?;
        if !target.join("Contents/Info.plist").exists() {
            bail!("{}", l!("アイコンを付ける先のアプリが見つかりません。同期してから試してください: {}", "The app to apply the icon to was not found. Sync, then try again: {}", target.display()));
        }
        Self::registered_app_info(&target, bundle_id)?;
        Self::load_image(image)?;
        let old = entries[i].icon_path.clone();
        let stored = self.store_image(bundle_id, image)?;
        let result = (|| {
            Self::apply_icon(&stored, &target)?;
            entries[i].icon_path = stored.clone();
            if let Err(e) = self.save_entries(&entries) {
                // apply_icon は失敗時に Icon\r を外すので、ここでも前の画像を付け直して登録と揃える
                if let Err(re) = Self::apply_icon(&old, &target) {
                    eprintln!("Cannot restore the previous image: {re:#}");
                }
                return Err(e);
            }
            Ok(())
        })();
        if let Err(e) = result {
            if !Self::has_custom_icon(&target) {
                if let Err(re) = Self::apply_icon(&old, &target) {
                    eprintln!("Cannot restore the previous image: {re:#}");
                }
            }
            if let Err(rm) = fs::remove_file(&stored) {
                eprintln!("Cleanup failed ({}): {rm}", stored.display());
            }
            return Err(e);
        }
        if let Err(rm) = fs::remove_file(&old) {
            if rm.kind() != std::io::ErrorKind::NotFound {
                eprintln!("Cannot remove the previous image ({}): {rm}", old.display());
            }
        }
        if let Some(anim) = &entries[i].animation {
            self.refresh_launcher(&entries[i], &anim.launcher_path, anim.direct)
                .context(tr("アイコンは変えましたが、Dock の動くタイルを更新できません", "The icon was changed, but the animated Dock tile could not be updated"))?;
        }
        Ok(entries[i].clone())
    }

    /// 登録が保存できなかったときに、付けたアイコンや複製を残さない
    fn undo(&self, entry: &Entry) {
        match entry.mode {
            Mode::InPlace => {
                if let Err(e) = Self::clear_icon(&entry.source_path) {
                    eprintln!("Cleanup failed: {e:#}");
                }
            }
            Mode::Clone => {
                if let Ok(clone) = self.clone_path(entry) {
                    Self::unregister(&clone);
                    if let Err(e) = fs::remove_dir_all(&clone) {
                        eprintln!("Cleanup failed ({}): {e}", clone.display());
                    }
                }
            }
        }
    }

    /// Dock を再起動して動くタイルを外したときは、その理由を返す
    pub fn remove(&self, bundle_id: &str) -> Result<Option<String>> {
        let _lock = self.lock()?;
        let mut entries = self.load_entries()?;
        let i = entries.iter().position(|e| e.bundle_id == bundle_id).ok_or_else(|| anyhow!("{}", l!("未登録です: {bundle_id}", "Not registered: {bundle_id}")))?;
        let entry = entries[i].clone();
        let target = self.target_path(&entry)?;
        if target.exists() {
            Self::registered_app_info(&target, bundle_id)?;
        }
        let mut warning = None;
        if let Some(anim) = &entry.animation {
            let _dock = self.dock_lock()?;
            warning = self.teardown_animation(&entry, anim)?;
            entries[i].animation = None;
            // 途中で失敗しても、Dock から外したことは登録に残す
            self.save_entries(&entries)?;
        }
        match entry.mode {
            Mode::InPlace => {
                if Self::has_custom_icon(&entry.source_path) {
                    Self::clear_icon(&entry.source_path)?;
                }
            }
            Mode::Clone => {
                let clone = self.clone_path(&entry)?;
                if Self::is_running(&entry.bundle_id, &clone) {
                    bail!("{}", l!("クローンが起動中です。終了してから実行してください: {}", "The clone is running. Quit it and try again: {}", clone.display()));
                }
                if clone.exists() {
                    Self::unregister(&clone);
                    fs::remove_dir_all(&clone)?;
                }
            }
        }
        entries.remove(i);
        self.save_entries(&entries)?;
        if entry.icon_path.exists() {
            if let Err(e) = fs::remove_file(&entry.icon_path) {
                let detail = l!("登録は削除しましたが、保存画像を消せません ({}): {e}", "The registration was removed, but the saved image could not be deleted ({}): {e}", entry.icon_path.display());
                eprintln!("{detail}");
                warning = Some(match warning {
                    Some(previous) => format!("{previous}。{detail}"),
                    None => detail,
                });
            }
        }
        Ok(warning)
    }

    /// 登録をすべて外す(アンインストール前に使う)。外せなかった登録があっても残りは続ける。
    /// 起動用アプリの置き場所が空になったら、そのフォルダも消す
    pub fn remove_all(&self) -> RemoveAll {
        let mut outcome = RemoveAll::default();
        let entries = match self.load_entries() {
            Ok(e) => e,
            Err(e) => {
                outcome.failed.push((self.entries_file().display().to_string(), format!("{e:#}")));
                return outcome;
            }
        };
        for entry in entries {
            match self.remove(&entry.bundle_id) {
                Ok(None) => {}
                Ok(Some(w)) => outcome.warnings.push(format!("{}: {w}", entry.display_name())),
                Err(e) => outcome.failed.push((entry.display_name(), format!("{e:#}"))),
            }
        }
        if outcome.failed.is_empty() {
            match fs::remove_dir(self.launchers_dir()) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => outcome.warnings.push(l!(
                    "起動用アプリの置き場所に DockMorph が作ったもの以外が残っているので、フォルダは残しました: {}",
                    "The launcher folder contains items DockMorph did not create, so it was kept: {}",
                    self.launchers_dir().display()
                )),
                Err(e) => outcome.warnings.push(l!("起動用アプリの置き場所を消せません ({}): {e}", "Cannot delete the launcher folder ({}): {e}", self.launchers_dir().display())),
            }
        }
        outcome
    }

    pub fn sync(&self) -> Result<Vec<SyncResult>> {
        let _lock = self.lock()?;
        let mut entries = self.load_entries()?;
        let before = entries.clone();
        let mut results = vec![];
        for entry in entries.iter_mut() {
            let id = entry.bundle_id.clone();
            results.push(match self.sync_entry(entry) {
                Ok(r) => r,
                Err(e) => SyncResult::Failed(id, format!("{e:#}")),
            });
        }
        // 定期実行で毎回書き込まないよう、変化があったときだけ保存する
        if entries != before {
            self.save_entries(&entries)?;
        }
        Ok(results)
    }

    fn sync_entry(&self, entry: &mut Entry) -> Result<SyncResult> {
        let id = entry.bundle_id.clone();
        let mut relocated = None;
        if !entry.source_path.join("Contents/Info.plist").exists() {
            let found = self
                .locate_app(&id)
                .ok_or_else(|| anyhow!("{}", l!("元のアプリが見つかりません (削除または移動された可能性): {}", "The original app was not found (it may have been deleted or moved): {}", entry.source_path.display())))?;
            if entry.mode == Mode::Clone && found.file_name() != entry.source_path.file_name() {
                bail!("{}", l!("元のアプリの名前が変わったため追従できません。登録し直してください: {}", "The original app was renamed, so it cannot be followed. Register it again: {}", found.display()));
            }
            entry.source_path = found.clone();
            relocated = Some(found);
        }
        let info = Self::registered_app_info(&entry.source_path, &id)?;
        let result = match entry.mode {
            Mode::InPlace => {
                if Self::has_custom_icon(&entry.source_path) {
                    SyncResult::UpToDate(id.clone())
                } else {
                    Self::apply_icon(&entry.icon_path, &entry.source_path)?;
                    entry.fingerprint = info.fingerprint;
                    SyncResult::Reapplied(id.clone())
                }
            }
            Mode::Clone => {
                let clone = self.clone_path(entry)?;
                let exists = clone.exists();
                if exists {
                    Self::registered_app_info(&clone, &id)?;
                }
                if info.fingerprint == entry.fingerprint && exists && Self::has_custom_icon(&clone) {
                    SyncResult::UpToDate(id.clone())
                } else if exists && Self::is_running(&id, &clone) {
                    return Ok(SyncResult::SkippedRunning(id));
                } else {
                    Self::make_clone(&entry.source_path, &clone, &entry.icon_path)?;
                    entry.fingerprint = info.fingerprint;
                    SyncResult::Recloned(id.clone())
                }
            }
        };
        if entry.animation.as_ref().is_some_and(|a| a.launcher_path.parent() != Some(self.launchers_dir().as_path())) {
            self.move_launcher(entry)?;
        }
        if let Some(anim) = &entry.animation {
            if !anim.launcher_path.join("Contents/Info.plist").exists() {
                bail!("{}", l!("Dock で動かすための起動用アプリが見つかりません。「Dock で動かす」をオフにしてからオンにし直してください: {}", "The launcher app for animating in the Dock was not found. Turn \"Animate in the Dock\" off and on again: {}", anim.launcher_path.display()));
            }
            let target = self.target_path(entry)?;
            let tile_image = self.tile_image_path(&entry.bundle_id);
            let image_matches = match fs::read(&tile_image) {
                Ok(bytes) => bytes == fs::read(&entry.icon_path)
                    .with_context(|| l!("画像を読めません: {}", "Cannot read the image: {}", entry.icon_path.display()))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(e).with_context(|| l!("画像を読めません: {}", "Cannot read the image: {}", tile_image.display())),
            };
            if Self::launcher_target(&anim.launcher_path).as_deref() != Some(target.as_path()) || !image_matches {
                self.refresh_launcher(entry, &anim.launcher_path, anim.direct)?;
            }
        }
        Ok(match (relocated, result) {
            (Some(path), SyncResult::UpToDate(_)) => SyncResult::Relocated(id, path),
            (_, r) => r,
        })
    }

    // ---- Dock で動かす(実験的) ----

    /// 置き場所が変わる前に作られた起動用アプリを今の置き場所へ移し、Dock のピン留めも付け替える
    fn move_launcher(&self, entry: &mut Entry) -> Result<()> {
        let Some(anim) = entry.animation.as_mut() else { return Ok(()) };
        let name = anim.launcher_path.file_name().ok_or_else(|| anyhow!("{}", l!("不正なパス: {:?}", "Invalid path: {:?}", anim.launcher_path)))?;
        let dest = self.launchers_dir().join(name);
        if dest.exists() {
            bail!("{}", l!("起動用アプリを移せません。移し先に同じ名前のものがあります: {}", "Cannot move the launcher app. Something with the same name exists at the destination: {}", dest.display()));
        }
        fs::create_dir_all(self.launchers_dir())?;
        let _dock = self.dock_lock()?;
        Self::unregister(&anim.launcher_path);
        fs::rename(&anim.launcher_path, &dest)
            .with_context(|| l!("起動用アプリを移せません: {} → {}", "Cannot move the launcher app: {} → {}", anim.launcher_path.display(), dest.display()))?;
        anim.launcher_path = dest.clone();
        Self::run(Command::new(LSREGISTER).arg("-f").arg(&dest))?;
        let id = Self::launcher_id(&entry.bundle_id);
        let url = Self::file_url(&dest)?;
        self.edit_dock(
            |dm| {
                let (original, mut dock) = Self::read_dock()?;
                let apps = Self::persistent_apps(&mut dock)?;
                let Some(i) = apps.iter().position(|t| Self::tile_matches(t, &id, &url)) else { return Ok(Some(())) };
                if Self::tile_matches(&apps[i], "", &url) {
                    return Ok(Some(())); // すでに新しい場所を指している
                }
                apps[i] = Self::app_tile(&url);
                dm.write_dock(&original, &dock).map(Some)
            },
            |apps| !apps.iter().any(|t| Self::tile_matches(t, &id, "") && !Self::tile_matches(t, "", &url)),
        )?;
        // 新しい場所のアプリは一度起動しないと Dock がプラグインを読み込まない(enable_animation と同じ理由)
        Self::run(Command::new("/usr/bin/open").args(["-W", "-g", "-n"]).arg(&dest).args(["--args", "--dm-register"]))
    }

    fn launcher_id(bundle_id: &str) -> String {
        format!("app.dockmorph.launcher.{bundle_id}")
    }

    fn file_url(path: &Path) -> Result<String> {
        let url = objc2_foundation::NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&path.to_string_lossy()), true);
        Ok(url.absoluteString().ok_or_else(|| anyhow!("{}", l!("URL にできません: {}", "Cannot convert to a URL: {}", path.display())))?.to_string())
    }

    fn launcher_target(launcher: &Path) -> Option<PathBuf> {
        let info = plist::Value::from_file(launcher.join("Contents/Info.plist")).ok()?;
        info.as_dictionary()?.get("DMTargetApp")?.as_string().map(PathBuf::from)
    }

    fn run(cmd: &mut Command) -> Result<()> {
        let output = cmd.output().with_context(|| l!("実行できません: {cmd:?}", "Cannot run: {cmd:?}"))?;
        if !output.status.success() {
            bail!("{}", l!("失敗 ({}): {cmd:?} {}", "Failed ({}): {cmd:?} {}", output.status, String::from_utf8_lossy(&output.stderr).trim()));
        }
        Ok(())
    }

    /// Dock のプラグインが読むタイルの画像。起動用アプリの外に置く。中に置くと画像を変えるたびに署名し直すことになり、
    /// ad-hoc 署名では macOS から別のアプリに見えて、マイク・カメラなどの許可が外れる(実測)
    fn tile_image_path(&self, bundle_id: &str) -> PathBuf {
        self.home.join("Tiles").join(bundle_id)
    }

    /// 起動用アプリの Info.plist・タイルの画像・署名・静止画のアイコンを、登録の今の状態に合わせて書き直す。
    /// 署名し直すのは、Info.plist か中身が変わったときだけ(許可を外さないため)
    fn refresh_launcher(&self, entry: &Entry, launcher: &Path, direct: bool) -> Result<()> {
        let id = Self::launcher_id(&entry.bundle_id);
        let mut d = plist::Dictionary::new();
        let s = |v: &str| plist::Value::String(v.to_string());
        d.insert("CFBundleIdentifier".into(), s(&id));
        d.insert("CFBundleName".into(), s(&entry.display_name()));
        d.insert("CFBundleExecutable".into(), s("DMLauncher"));
        d.insert("CFBundlePackageType".into(), s("APPL"));
        d.insert("CFBundleShortVersionString".into(), s("1"));
        d.insert("CFBundleVersion".into(), s("1"));
        d.insert("LSMinimumSystemVersion".into(), s("14.0"));
        d.insert("NSHighResolutionCapable".into(), plist::Value::Boolean(true));
        d.insert("NSDockTilePlugIn".into(), s("DMAnimTile.docktileplugin"));
        d.insert("DMTargetApp".into(), s(&self.target_path(entry)?.to_string_lossy()));
        d.insert("DMTargetBundleID".into(), s(&entry.bundle_id));
        d.insert("DMDirect".into(), plist::Value::Boolean(direct));
        d.insert("DMRegistry".into(), s(&self.entries_file().to_string_lossy()));
        let tile = self.tile_image_path(&entry.bundle_id);
        d.insert("DMTileImage".into(), s(&tile.to_string_lossy()));
        // exec したプロセスのマイク・カメラなどの許可は、起動したバンドル(起動用アプリ)の Info.plist で判定される。
        // 利用目的の説明が無いと、アプリがマイクに触れた時点で macOS がアプリを強制終了する(実測)ので、本物の説明を写す
        if direct {
            let real = plist::Value::from_file(entry.source_path.join("Contents/Info.plist"))
                .with_context(|| l!("アプリとして読めません: {}", "Cannot read as an app: {}", entry.source_path.display()))?;
            for (k, v) in real.as_dictionary().into_iter().flatten() {
                if k.starts_with("NS") && k.ends_with("UsageDescription") {
                    d.insert(k.clone(), v.clone());
                }
            }
        }
        // 本物を別に開く方式では、受け持ってもタイルは分かれるので受け持たない
        let schemes: Vec<Scheme> = if direct {
            Self::declared_schemes(&entry.source_path.join("Contents/Info.plist"))?
                .into_iter()
                // ほかのアプリが既定のものは奪わない。作り直し・入れ替えのときは、すでに受け持っているものも続けて持つ
                .filter(|c| c.handled_by(&entry.bundle_id) || c.handled_by(&id))
                .collect()
        } else {
            vec![]
        };
        if !schemes.is_empty() {
            let mut u = plist::Dictionary::new();
            u.insert("CFBundleURLName".into(), s(&id));
            u.insert("CFBundleTypeRole".into(), s("Editor"));
            u.insert("CFBundleURLSchemes".into(), plist::Value::Array(schemes.iter().map(|c| c.0.as_str().into()).collect()));
            d.insert("CFBundleURLTypes".into(), plist::Value::Array(vec![u.into()]));
        }
        // Dock 側のプラグインが周回ごとに読み直すので、書きかけを読ませないよう rename で置き換える
        fs::create_dir_all(tile.parent().expect("tile image path has a parent"))?;
        let tmp = tile.with_extension("tmp");
        fs::copy(&entry.icon_path, &tmp).with_context(|| l!("画像をコピーできません: {}", "Cannot copy the image: {}", entry.icon_path.display()))?;
        fs::rename(&tmp, &tile)?;
        let info_path = launcher.join("Contents/Info.plist");
        let info = plist::Value::Dictionary(d);
        let changed = match plist::Value::from_file(&info_path) {
            Ok(current) => current != info,
            Err(e) if e.as_io().is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) => true,
            Err(e) => return Err(e).with_context(|| l!("読めません: {}", "Cannot read: {}", info_path.display())),
        };
        if changed {
            info.to_file_xml(&info_path)?;
        }
        // 画像を中に置いていた以前の起動用アプリの Contents/Resources/tile-image は消さない。Dock は読み込み済みの
        // 古いプラグインを Dock の再起動まで使い続け、古いプラグインはそこを読むので、消すとタイルが止まる
        // 雛形の入れ替えで実行ファイルが変わったときも署名し直す
        // ad-hoc で署名していた起動用アプリも、ここで一度だけこの Mac の証明書で署名し直す(許可はこの 1 回だけ外れる)
        let signer = signing::Signer::load_or_create(&self.home.join("Signing"))?;
        if changed || !signer.signed(launcher)? {
            // codesign は Icon\r や FinderInfo の付いたバンドルを署名しないので、付け直しの前に一度外す
            if Self::has_custom_icon(launcher) {
                Self::clear_icon(launcher)?;
            }
            // 中のプラグインは雛形の署名のまま触らない。Dock が読み込み中のプラグインの実体を書き換えないため
            signer.sign(launcher)?;
        }
        // プラグインが読み込まれるまでの間や、読み込まれなかったときに出る静止画。Icon\r は署名の対象外
        Self::apply_icon(&entry.icon_path, launcher)?;
        Self::run(Command::new(LSREGISTER).arg("-f").arg(launcher))?;
        // 宣言を登録してからでないと、LaunchServices は起動用アプリを既定にできない
        for c in &schemes {
            c.set_default_handler(launcher)?;
        }
        Ok(())
    }

    /// Info.plist が宣言している URL スキーム。http(s) は既定のブラウザの変更になり、macOS が確認を出すので除く
    fn declared_schemes(info_plist: &Path) -> Result<Vec<Scheme>> {
        let plist = match plist::Value::from_file(info_plist) {
            Ok(p) => p,
            Err(e) if e.as_io().is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) => return Ok(vec![]),
            Err(e) => return Err(e).with_context(|| l!("読めません: {}", "Cannot read: {}", info_plist.display())),
        };
        let mut schemes = vec![];
        let types = plist.as_dictionary().and_then(|d| d.get("CFBundleURLTypes")).and_then(|v| v.as_array());
        for t in types.into_iter().flatten().filter_map(|t| t.as_dictionary()?.get("CFBundleURLSchemes")?.as_array()).flatten() {
            let Some(s) = t.as_string().map(str::to_lowercase) else { continue };
            let c = Scheme(s.clone());
            if s != "http" && s != "https" && !schemes.contains(&c) {
                schemes.push(c);
            }
        }
        Ok(schemes)
    }

    /// 起動用アプリが受け持っていた URL スキームの既定を本物に返す。起動用アプリを消す前に呼ぶ
    fn release_schemes(entry: &Entry, launcher: &Path) -> Result<()> {
        let id = Self::launcher_id(&entry.bundle_id);
        for c in Self::declared_schemes(&launcher.join("Contents/Info.plist"))? {
            // 切り替えた直後は問い合わせに前の既定が返ることがある(実測)ので、本物が既定に見えても戻しておく。
            // ユーザーがその後ほかのアプリを既定にしたものだけは触らない
            if c.handled_by(&id) || c.handled_by(&entry.bundle_id) {
                c.set_default_handler(&entry.source_path)?;
            }
        }
        Ok(())
    }

    fn read_dock() -> Result<(Vec<u8>, plist::Value)> {
        let output = Command::new("/usr/bin/defaults").args(["export", "com.apple.dock", "-"]).output()?;
        if !output.status.success() {
            bail!("{}", l!("Dock の設定を読めません ({}): {}", "Cannot read the Dock settings ({}): {}", output.status, String::from_utf8_lossy(&output.stderr).trim()));
        }
        let value = plist::Value::from_reader(std::io::Cursor::new(&output.stdout)).context(tr("Dock の設定を解釈できません", "Cannot parse the Dock settings"))?;
        Ok((output.stdout, value))
    }

    /// 書き換える前の設定を毎回残してから、cfprefsd 経由で書き込んで Dock を再起動する
    fn write_dock(&self, original: &[u8], value: &plist::Value) -> Result<()> {
        let dir = self.dock_backups_dir();
        fs::create_dir_all(&dir)?;
        use std::io::Write;
        let (_, mut backup) = Self::create_unique_file(&dir, "com.apple.dock", "plist")?;
        backup.write_all(original)?;
        backup.sync_all()?;
        let mut backups = fs::read_dir(&dir)?.map(|e| e.map(|e| e.path())).collect::<std::io::Result<Vec<_>>>()?;
        backups.sort();
        for old in backups.iter().take(backups.len().saturating_sub(20)) {
            fs::remove_file(old)?;
        }
        let tmp = self.home.join("dock.plist.tmp");
        value.to_file_xml(&tmp)?;
        let imported = Self::run(Command::new("/usr/bin/defaults").args(["import", "com.apple.dock"]).arg(&tmp));
        fs::remove_file(&tmp)?;
        imported?;
        Self::restart_dock()
    }

    fn restart_dock() -> Result<()> {
        let before = Self::dock_pid();
        Self::run(Command::new("/usr/bin/killall").arg("Dock"))?;
        // launchd が Dock を起こし直してタイルを並べ終えるまで待つ。続けてタイルに対して行う操作を空振りさせないため
        let start = std::time::Instant::now();
        let pid = loop {
            std::thread::sleep(std::time::Duration::from_millis(200));
            if let Some(p) = Self::dock_pid().filter(|p| Some(*p) != before) {
                break p;
            }
            if start.elapsed() > std::time::Duration::from_secs(10) {
                bail!("{}", l!("Dock が再起動しません", "The Dock did not restart"));
            }
        };
        if !dock_ax::trusted() {
            // タイルが並んだことを確かめる手段が AX しかない。許可がなければ実測で足りた時間だけ待つ
            std::thread::sleep(std::time::Duration::from_secs(2));
            return Ok(());
        }
        // 並べている途中はタイルの数が増えていく。2 回続けて同じ数なら並べ終えたと見なす
        let mut last = 0;
        while start.elapsed() < std::time::Duration::from_secs(20) {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let n = dock_ax::tile_count(pid);
            if n > 0 && n == last {
                return Ok(());
            }
            last = n;
        }
        bail!("{}", l!("再起動した Dock にタイルが並びません", "The restarted Dock does not show its tiles"))
    }

    /// 起動して間もない Dock は、終了させられるときに自分の状態を書き戻して、直前に書いた設定を消す(実測。
    /// 再起動から数秒以内に書き換えると消え、しばらくたってからなら残った)。起動から一定時間たつまで待つ
    fn wait_dock_settled() {
        const SETTLED_SECS: u64 = 6;
        for _ in 0..30 {
            match Self::dock_uptime_secs() {
                Some(up) if up < SETTLED_SECS => std::thread::sleep(std::time::Duration::from_millis(500)),
                _ => return,
            }
        }
    }

    /// Dock はタイルの並べ替え・追加・削除を約 4 秒遅れて設定へ書く(実測)。書かれる前に設定を読んで書き戻すと、
    /// ユーザーの直前の操作が消える。画面のタイルの並びと設定のピン留めが一致するまで待つ。
    /// 一致を確かめられるのは AX の許可があるときだけ。8 秒たっても一致しなければ記録だけ残して進む
    /// (スペーサーや、メニューで残したタイルが Dock の再起動まで右側に出ている状態など、見比べ方が合わない並びで
    /// 操作を止め続けないため)
    fn wait_dock_flushed() {
        if !dock_ax::trusted() {
            return;
        }
        let start = std::time::Instant::now();
        let mut last_error = None;
        while start.elapsed() < std::time::Duration::from_secs(8) {
            match Self::dock_flushed() {
                Ok(true) => return,
                Ok(false) => last_error = None,
                Err(e) => last_error = Some(e),
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        match last_error {
            Some(e) => eprintln!("Cannot compare the Dock's tiles with its settings: {e:#}"),
            None => eprintln!("The Dock's tiles still differ from its settings after 8 seconds; continuing"),
        }
    }

    fn dock_flushed() -> Result<bool> {
        let pid = Self::dock_pid().ok_or_else(|| anyhow!("{}", l!("Dock が起動していません", "The Dock is not running")))?;
        let shown = dock_ax::shown_apps(pid)?;
        let (_, mut dock) = Self::read_dock()?;
        let pinned: Vec<Option<PathBuf>> = Self::persistent_apps(&mut dock)?
            .iter()
            .filter(|t| t.as_dictionary().and_then(|d| d.get("tile-type")).and_then(|v| v.as_string()).is_none_or(|k| k == "file-tile"))
            .map(|t| {
                let url = t.as_dictionary()?.get("tile-data")?.as_dictionary()?.get("file-data")?.as_dictionary()?.get("_CFURLString")?.as_string()?;
                let url = objc2_foundation::NSURL::URLWithString(&NSString::from_str(url))?;
                Some(PathBuf::from(url.path()?.to_string()))
            })
            .collect();
        let Some(boundary) = pinned.len().checked_sub(1) else { return Ok(true) };
        if shown.len() <= boundary || !shown[boundary].1 {
            return Ok(false);
        }
        let same = |a: &Path, b: &Path| a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y);
        Ok(pinned.iter().zip(&shown).all(|(p, (s, _))| match (p, s) {
            (Some(p), Some(s)) => same(p, s),
            _ => true,
        }))
    }

    fn dock_uptime_secs() -> Option<u64> {
        let pid = Self::dock_pid()?;
        let output = Command::new("/bin/ps").args(["-o", "etime=", "-p", &pid.to_string()]).output().ok()?;
        // [[dd-]hh:]mm:ss
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let (days, rest) = match text.split_once('-') {
            Some((d, r)) => (d.parse::<u64>().ok()?, r.to_string()),
            None => (0, text),
        };
        let secs = rest.split(':').try_fold(0u64, |acc, part| part.parse::<u64>().ok().map(|v| acc * 60 + v))?;
        Some(days * 86400 + secs)
    }

    /// ファストユーザスイッチで別のユーザーの Dock も動いているので、自分の Dock だけを見る
    fn dock_pid() -> Option<u32> {
        let uid = unsafe { libc::getuid() }.to_string();
        let output = Command::new("/usr/bin/pgrep").args(["-x", "-U", &uid, "Dock"]).output().ok()?;
        String::from_utf8_lossy(&output.stdout).lines().next()?.trim().parse().ok()
    }

    fn tile_matches(tile: &plist::Value, bundle_id: &str, url: &str) -> bool {
        let Some(data) = tile.as_dictionary().and_then(|t| t.get("tile-data")).and_then(|v| v.as_dictionary()) else { return false };
        let id = data.get("bundle-identifier").and_then(|v| v.as_string());
        let u = data.get("file-data").and_then(|v| v.as_dictionary()).and_then(|f| f.get("_CFURLString")).and_then(|v| v.as_string());
        id == Some(bundle_id) || u == Some(url)
    }

    fn app_tile(url: &str) -> plist::Value {
        let mut file = plist::Dictionary::new();
        file.insert("_CFURLString".into(), plist::Value::String(url.to_string()));
        file.insert("_CFURLStringType".into(), plist::Value::Integer(15.into()));
        let mut data = plist::Dictionary::new();
        data.insert("file-data".into(), plist::Value::Dictionary(file));
        let mut tile = plist::Dictionary::new();
        tile.insert("tile-data".into(), plist::Value::Dictionary(data));
        tile.insert("tile-type".into(), plist::Value::String("file-tile".into()));
        plist::Value::Dictionary(tile)
    }

    fn persistent_apps(dock: &mut plist::Value) -> Result<&mut Vec<plist::Value>> {
        let d = dock.as_dictionary_mut().ok_or_else(|| anyhow!("{}", l!("Dock の設定が辞書ではありません", "The Dock settings are not a dictionary")))?;
        if !d.contains_key("persistent-apps") {
            d.insert("persistent-apps".into(), plist::Value::Array(vec![]));
        }
        d.get_mut("persistent-apps").and_then(|v| v.as_array_mut()).ok_or_else(|| anyhow!("{}", l!("Dock のピン留めが配列ではありません", "The Dock's pinned apps are not an array")))
    }

    /// Dock は再起動の直後などに自分の状態を書き戻すことがあり、書き込んだ設定が消えることがある(実測)。
    /// 書いたあとに読み直して、期待どおりでなければやり直す
    fn edit_dock<T>(&self, edit: impl Fn(&Self) -> Result<Option<T>>, applied: impl Fn(&[plist::Value]) -> bool) -> Result<Option<T>> {
        for _ in 0..3 {
            Self::wait_dock_settled();
            Self::wait_dock_flushed();
            let result = edit(self)?;
            let (_, mut dock) = Self::read_dock()?;
            if applied(Self::persistent_apps(&mut dock)?) {
                return Ok(result);
            }
            eprintln!("The Dock settings were not applied, so retrying");
        }
        bail!("{}", l!("Dock の設定を書き換えられません(Dock が書き戻してしまいます)", "Cannot rewrite the Dock settings (the Dock writes them back)"))
    }

    /// 本物がピン留めされていればその位置を置き換え、なければ末尾に足す。置き換えたら true
    fn pin_launcher(&self, entry: &Entry, launcher: &Path) -> Result<bool> {
        let launcher_url = Self::file_url(launcher)?;
        let id = Self::launcher_id(&entry.bundle_id);
        let replaced = std::cell::Cell::new(false);
        self.edit_dock(
            |dm| {
                replaced.set(dm.pin_launcher_once(entry, launcher)? || replaced.get());
                Ok(Some(()))
            },
            |apps| apps.iter().any(|t| Self::tile_matches(t, &id, &launcher_url)),
        )?;
        Ok(replaced.get())
    }

    /// Dock を再起動せずにピン留めする。タイルを足す操作は Dock のメニューに無いので、起動用アプリを起動したままにして
    /// 起動中のタイルを出し、そのメニューの「Dock に残す」を押す。設定上はアプリの並びの末尾に付く。
    /// 本物がピン留めされていたら、そちらはメニューで外す
    fn pin_by_menu(&self, entry: &Entry, launcher: &Path) -> Result<()> {
        let pid = Self::dock_pid().ok_or_else(|| anyhow!("{}", l!("Dock が起動していません", "The Dock is not running")))?;
        let launcher_url = Self::file_url(launcher)?;
        let id = Self::launcher_id(&entry.bundle_id);
        Self::run(Command::new("/usr/bin/open").args(["-g", "-n"]).arg(launcher).args(["--args", "--dm-hold"]))?;
        let kept = (|| {
            let start = std::time::Instant::now();
            while !dock_ax::keep(pid, launcher)? {
                if start.elapsed() > std::time::Duration::from_secs(10) {
                    bail!("{}", l!("起動用アプリのタイルが Dock に出ません", "The launcher app's tile does not appear in the Dock"));
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Self::wait_pinned(|apps| apps.iter().any(|t| Self::tile_matches(t, &id, &launcher_url)))
        })();
        let executable = launcher.join("Contents/MacOS/DMLauncher");
        for held in Self::pids_running(&executable) {
            unsafe { libc::kill(held, libc::SIGTERM) };
        }
        kept?;
        for real in [entry.source_path.clone(), self.target_path(entry)?] {
            let url = Self::file_url(&real)?;
            let (_, mut dock) = Self::read_dock()?;
            if !Self::pinned_urls(&mut dock)?.contains(&url) {
                continue;
            }
            if !dock_ax::unpin(pid, &real)? {
                bail!("{}", l!("Dock に本物のタイルが見つかりません: {}", "The real app's tile was not found in the Dock: {}", real.display()));
            }
            Self::wait_pinned(|apps| !apps.iter().any(|t| Self::tile_matches(t, "", &url)))?;
        }
        Ok(())
    }

    /// Dock は設定ファイルへ数秒遅れて書く(実測で約 4 秒)。書かれる前に続きの処理が設定を読むと古い並びを見る
    fn wait_pinned(done: impl Fn(&[plist::Value]) -> bool) -> Result<()> {
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(10) {
            let (_, mut dock) = Self::read_dock()?;
            if done(Self::persistent_apps(&mut dock)?) {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        bail!("{}", l!("メニューを操作しましたが、Dock の設定に反映されません", "The menu was operated, but the Dock settings did not change"))
    }

    fn pids_running(executable: &Path) -> Vec<i32> {
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        let mut pids = vec![0i32; count.max(0) as usize * 2];
        let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * std::mem::size_of::<i32>()) as i32) };
        pids.truncate(n.max(0) as usize);
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        pids.into_iter()
            .filter(|pid| {
                let len = unsafe { libc::proc_pidpath(*pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
                len > 0 && Path::new(std::ffi::OsStr::from_bytes(&buf[..len as usize])) == executable
            })
            .collect()
    }

    fn pin_launcher_once(&self, entry: &Entry, launcher: &Path) -> Result<bool> {
        let (original, mut dock) = Self::read_dock()?;
        let launcher_url = Self::file_url(launcher)?;
        let source_url = Self::file_url(&entry.source_path)?;
        let target_url = Self::file_url(&self.target_path(entry)?)?;
        let apps = Self::persistent_apps(&mut dock)?;
        let replaced = Self::pin_tile(apps, entry, &launcher_url, &source_url, &target_url);
        self.write_dock(&original, &dock)?;
        Ok(replaced)
    }

    fn pin_tile(apps: &mut Vec<plist::Value>, entry: &Entry, launcher_url: &str, source_url: &str, target_url: &str) -> bool {
        let id = Self::launcher_id(&entry.bundle_id);
        let previous = apps.iter().position(|t| Self::tile_matches(t, &id, launcher_url));
        apps.retain(|t| !Self::tile_matches(t, &id, launcher_url));
        let real = apps.iter().position(|t| {
            Self::tile_matches(t, &entry.bundle_id, source_url) || Self::tile_matches(t, &entry.bundle_id, target_url)
        });
        let tile = Self::app_tile(launcher_url);
        match real {
            Some(i) => apps[i] = tile,
            None => apps.insert(previous.unwrap_or(apps.len()).min(apps.len()), tile),
        }
        real.is_some()
    }

    /// 本物を元の位置に戻す必要がなければ、Dock のタイルのメニューで外す(Dock を再起動しない)。
    /// メニューで外せなかったときは Dock の設定を書き換えて再起動し、その理由を返す
    fn unpin_launcher(&self, entry: &Entry, anim: &Animation) -> Result<Option<String>> {
        let launcher_url = Self::file_url(&anim.launcher_path)?;
        let source_url = Self::file_url(&entry.source_path)?;
        let id = Self::launcher_id(&entry.bundle_id);
        let (_, mut dock) = Self::read_dock()?;
        let apps = Self::persistent_apps(&mut dock)?;
        let pinned = apps.iter().any(|t| Self::tile_matches(t, &id, &launcher_url));
        // メニューではタイルを外せても足せないので、本物を戻すときは書き換えと再起動が要る
        let restore_real = anim.replaced_pin && !apps.iter().any(|t| Self::tile_matches(t, &entry.bundle_id, &source_url));
        if !pinned && !restore_real {
            return Ok(None);
        }
        let mut fallback = None;
        // 本物を元の位置に戻すには Dock の再起動が要る。起動中のほかの動くタイルが分かれるので、そのときは位置を諦める
        let keep_dock = restore_real && dock_ax::trusted() && self.others_joined(&entry.bundle_id)?;
        if !restore_real || keep_dock {
            let unpinned = if pinned { self.unpin_by_menu(anim, &id, &launcher_url) } else { Ok(()) };
            match unpinned {
                Ok(()) if keep_dock => {
                    // 起動中の本物のタイルなら、メニューでピン留めに戻せる
                    let kept = Self::dock_pid().is_some_and(|pid| dock_ax::keep(pid, &entry.source_path).unwrap_or(false));
                    return Ok((!kept).then(|| l!("起動中のほかの動くタイルを分けないよう Dock を再起動しなかったので、{} を Dock に戻していません。必要なら Dock に置き直してください", "To avoid splitting other running animated tiles, the Dock was not restarted, so {} was not put back in the Dock. Place it in the Dock again if you need it",
                        entry.display_name()
                    )));
                }
                Ok(()) => return Ok(None),
                Err(e) => {
                    let hint = if dock_ax::trusted() {
                        String::new()
                    } else {
                        tr("。システム設定 › プライバシーとセキュリティ › アクセシビリティで DockMorph を許可すると、再起動せずに外せます", ". Allow DockMorph in System Settings › Privacy & Security › Accessibility to remove it without restarting").into()
                    };
                    fallback = Some(l!("Dock のメニューから外せなかったので、Dock を再起動して外しました({e:#}){hint}", "The tile could not be removed from the Dock menu, so the Dock was restarted to remove it ({e:#}){hint}"));
                }
            }
        }
        self.edit_dock(
            |dm| dm.unpin_launcher_once(entry, anim).map(Some),
            |apps| !apps.iter().any(|t| Self::tile_matches(t, &id, &launcher_url))
                && (!anim.replaced_pin || apps.iter().any(|t| Self::tile_matches(t, &entry.bundle_id, &source_url))),
        )?;
        Ok(fallback)
    }

    fn unpin_by_menu(&self, anim: &Animation, id: &str, launcher_url: &str) -> Result<()> {
        let pid = Self::dock_pid().ok_or_else(|| anyhow!("{}", l!("Dock が起動していません", "The Dock is not running")))?;
        if !dock_ax::unpin(pid, &anim.launcher_path)? {
            bail!("{}", l!("Dock に起動用アプリのタイルが見つかりません", "The launcher app's tile was not found in the Dock"));
        }
        Self::wait_pinned(|apps| !apps.iter().any(|t| Self::tile_matches(t, id, launcher_url)))
    }

    fn unpin_launcher_once(&self, entry: &Entry, anim: &Animation) -> Result<()> {
        let (original, mut dock) = Self::read_dock()?;
        let launcher_url = Self::file_url(&anim.launcher_path)?;
        let source_url = Self::file_url(&entry.source_path)?;
        let apps = Self::persistent_apps(&mut dock)?;
        let at = apps.iter().position(|t| Self::tile_matches(t, &Self::launcher_id(&entry.bundle_id), &launcher_url));
        apps.retain(|t| !Self::tile_matches(t, &Self::launcher_id(&entry.bundle_id), &launcher_url));
        let real_pinned = apps.iter().any(|t| Self::tile_matches(t, &entry.bundle_id, &source_url));
        if anim.replaced_pin && !real_pinned {
            // ユーザーが起動用アプリを Dock から外していたら、元の位置が分からないので末尾に戻す
            let i = at.unwrap_or(apps.len()).min(apps.len());
            apps.insert(i, Self::app_tile(&source_url));
        }
        if at.is_none() && !(anim.replaced_pin && !real_pinned) {
            return Ok(()); // Dock に変更がないなら、再起動でちらつかせない
        }
        self.write_dock(&original, &dock)
    }

    fn teardown_animation(&self, entry: &Entry, anim: &Animation) -> Result<Option<String>> {
        let warning = self.unpin_launcher(entry, anim)?;
        if anim.launcher_path.exists() {
            Self::release_schemes(entry, &anim.launcher_path)?;
            Self::unregister(&anim.launcher_path);
            fs::remove_dir_all(&anim.launcher_path)
                .with_context(|| l!("起動用アプリを消せません: {}", "Cannot delete the launcher app: {}", anim.launcher_path.display()))?;
        }
        match fs::remove_file(self.tile_image_path(&entry.bundle_id)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| l!("タイルの画像を消せません: {}", "Cannot delete the tile image: {}", self.tile_image_path(&entry.bundle_id).display())),
        }
        Ok(warning)
    }

    /// template は DockMorph.app に同梱の Launcher.app(プラグイン入りの雛形)
    /// pin が false なら Dock の並びには触らない(Dock も再起動しない)。起動用アプリを Spotlight などから開くと、
    /// 起動中だけ Dock の右側に動くタイルが出る(実測)
    pub fn enable_animation(&self, bundle_id: &str, template: &Path, pin: bool) -> Result<AnimationResult> {
        let _lock = self.lock()?;
        let mut entries = self.load_entries()?;
        let i = entries.iter().position(|e| e.bundle_id == bundle_id).ok_or_else(|| anyhow!("{}", l!("未登録です: {bundle_id}", "Not registered: {bundle_id}")))?;
        if entries[i].animation.is_some() {
            bail!("{}", l!("すでにオンです: {}", "Already on: {}", entries[i].display_name()));
        }
        let _dock = self.dock_lock()?;
        Self::registered_app_info(&entries[i].source_path, bundle_id)?;
        Self::registered_app_info(&self.target_path(&entries[i])?, bundle_id)?;
        if !template.join("Contents/PlugIns/DMAnimTile.docktileplugin/Contents/MacOS/DMAnimTile").exists() {
            bail!("{}", l!("起動用アプリの雛形が見つかりません。DockMorph.app から起動してください: {}", "Launcher app template not found. Launch from DockMorph.app: {}", template.display()));
        }
        let name = entries[i].source_path.file_name().ok_or_else(|| anyhow!("{}", l!("不正なパス: {:?}", "Invalid path: {:?}", entries[i].source_path)))?;
        let launcher = self.launchers_dir().join(name);
        if let Some(other) = entries.iter().find(|e| e.animation.as_ref().is_some_and(|a| a.launcher_path == launcher)) {
            bail!("{}", l!("同じ名前のアプリ ({}) が Dock で動かす設定になっています: {}", "An app with the same name ({}) is already animated in the Dock: {}", other.bundle_id, launcher.display()));
        }
        if launcher.try_exists()? {
            bail!("{}", l!("起動用アプリの作成先に未登録のファイルがあります。別の場所へ移してから再試行してください: {}", "The launcher destination contains an unregistered file. Move it elsewhere and retry: {}", launcher.display()));
        }
        fs::create_dir_all(self.launchers_dir())?;
        let fallback_reason = self.protected_data(&entries[i])?.map(|p| {
            l!("このアプリのデータは macOS に保護されていて({})、起動用アプリから直接起動するとアプリが自分のデータを読めなくなります。そのため本物を別に開く方式にしました。本物の起動中は Dock にタイルが 2 つ並びます", "This app's data is protected by macOS ({}), and launching it directly from the launcher app would stop it reading its own data. DockMorph therefore opens the real app separately, and two tiles appear in the Dock while it runs", p.display())
        });
        let direct = fallback_reason.is_none();
        let mut pinned_animation = None;
        let mut pin_note = None;
        let result = (|| {
            Self::run(Command::new("/usr/bin/ditto").arg(template).arg(&launcher))?;
            fs::write(launcher.join(LAUNCHER_VERSION), Self::launcher_version(template)?)?;
            self.refresh_launcher(&entries[i], &launcher, direct)?;
            let created = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
            let mut anim = Animation { launcher_path: launcher.clone(), replaced_pin: false, direct, created, auto_rejoin: true, restart_on_split: false };
            if pin {
                let (_, mut dock) = Self::read_dock()?;
                let source_url = Self::file_url(&entries[i].source_path)?;
                let target_url = Self::file_url(&self.target_path(&entries[i])?)?;
                anim.replaced_pin = Self::persistent_apps(&mut dock)?.iter().any(|tile| {
                    Self::tile_matches(tile, bundle_id, &source_url) || Self::tile_matches(tile, bundle_id, &target_url)
                });
                pinned_animation = Some(anim.clone());
                // Dock を再起動すると、起動中のほかの動くタイルが分かれる。そのときだけメニューでピン留めする。
                // メニューで残したタイルは、Dock が次に再起動するまで右側(起動中のアプリの並び)に出たままになる(実測)ので、
                // 分かれるタイルが無ければ、すぐ正しい位置に出る再起動のほうを使う
                let others = self.others_joined(bundle_id)?;
                let by_menu = if !others {
                    Err(String::new())
                } else if dock_ax::trusted() {
                    self.pin_by_menu(&entries[i], &launcher).map_err(|e| format!("{e:#}"))
                } else {
                    Err(tr("アクセシビリティの許可がありません", "Accessibility permission is not granted").into())
                };
                match by_menu {
                    Ok(()) => {
                        pin_note = Some(tr("起動中のほかの動くタイルを分けないよう、Dock を再起動せずに置きました。動くタイルはいったん Dock の右側に出ていて、Dock が次に再起動したとき(ログインし直しなど)にアプリの並びの末尾へ移ります", "To avoid splitting other running animated tiles, the tile was placed without restarting the Dock. It appears on the right side of the Dock for now and moves to the end of the apps at the next Dock restart (for example after logging in again)").into());
                    }
                    Err(why) => {
                        anim.replaced_pin |= self.pin_launcher(&entries[i], &launcher)?;
                        pinned_animation = Some(anim.clone());
                        // 一度も起動されていないアプリは、ピン留めしただけでは Dock がプラグインを読み込まない。ピン留めのあとに
                        // 一度起動すると読み込む(実測)。本物は開かずにすぐ終了する引数で起動する
                        Self::run(Command::new("/usr/bin/open").args(["-W", "-g", "-n"]).arg(&launcher).args(["--args", "--dm-register"]))?;
                        if others {
                            pin_note = Some(l!("Dock を再起動して置いたので、起動中のほかの動くタイルが分かれました({why})。分かれたアプリは「まとめ直す」で戻せます", "The Dock was restarted to place the tile, so other running animated tiles split ({why}). Use \"Rejoin\" to restore the split apps"));
                        }
                    }
                }
            }
            entries[i].animation = Some(anim);
            self.save_entries(&entries)?;
            Ok(())
        })();
        if let Err(e) = result {
            if let Some(anim) = &pinned_animation {
                match self.unpin_launcher(&entries[i], anim) {
                    Ok(Some(w)) => eprintln!("{w}"),
                    Ok(None) => {}
                    Err(u) => {
                        entries[i].animation = Some(anim.clone());
                        self.save_entries(&entries).context(tr("Dock の復元に失敗し、起動用アプリの登録も保存できません", "Failed to restore the Dock and cannot save the launcher app's registration"))?;
                        return Err(e).context(l!("Dock を元に戻せません。起動用アプリと登録は保持しました。「Dock で動かす」をオフにして再試行してください: {u:#}", "Cannot restore the Dock. The launcher app and registration were kept. Turn \"Animate in the Dock\" off and try again: {u:#}"));
                    }
                }
            }
            if launcher.exists() {
                if let Err(r) = Self::release_schemes(&entries[i], &launcher) {
                    eprintln!("Cannot restore the default app to the real app: {r:#}");
                }
                Self::unregister(&launcher);
                if let Err(rm) = fs::remove_dir_all(&launcher) {
                    eprintln!("Cleanup failed ({}): {rm}", launcher.display());
                }
            }
            if let Err(rm) = fs::remove_file(self.tile_image_path(bundle_id)) {
                if rm.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("Cleanup failed ({}): {rm}", self.tile_image_path(bundle_id).display());
                }
            }
            return Err(e);
        }
        Ok(AnimationResult { entry: entries[i].clone(), fallback_reason, pin_note })
    }

    /// 本人以外のアクセスを macOS が止めるデータ(com.apple.macl 付き)を持つアプリか。exec した起動用アプリは
    /// 中身が本物でも本人と認められず、Firefox はプロファイルを読めなくなった(実測)。データの置き場所は
    /// アプリ次第なので、名前の一致する Application Support と entitlement の Group Containers だけを見る推定
    fn protected_data(&self, entry: &Entry) -> Result<Option<PathBuf>> {
        let library = PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow!("{}", l!("HOME が未設定です", "HOME is not set")))?).join("Library");
        let plist = plist::Value::from_file(entry.source_path.join("Contents/Info.plist"))
            .with_context(|| l!("アプリとして読めません: {}", "Cannot read as an app: {}", entry.source_path.display()))?;
        let d = plist.as_dictionary().ok_or_else(|| anyhow!("{}", l!("Info.plist が辞書ではありません", "Info.plist is not a dictionary")))?;
        let mut names: Vec<String> = ["CFBundleName", "CFBundleDisplayName", "CFBundleExecutable"]
            .iter()
            .filter_map(|k| d.get(*k).and_then(|v| v.as_string()).map(str::to_lowercase))
            .collect();
        names.push(entry.bundle_id.to_lowercase());
        names.push(entry.display_name().to_lowercase());
        let mut candidates = vec![library.join("Containers").join(&entry.bundle_id)];
        // 同じ開発元の別製品のグループ(Microsoft の oneauth など)まで拾うと、使ってもいないデータで誤判定する(VS Code で実測)。
        // アプリが entitlement で名乗ったグループだけを見る
        candidates.extend(Self::app_groups(&entry.source_path)?.into_iter().map(|g| library.join("Group Containers").join(g)));
        // 開発元のフォルダの下に置くアプリもある(Application Support/Google/Chrome など)ので 2 階層目まで見る
        let support = library.join("Application Support");
        let matching = |dir: &Path| -> Result<Vec<PathBuf>> {
            let mut found = vec![];
            match fs::read_dir(dir) {
                Ok(items) => {
                    for item in items {
                        let path = item?.path();
                        let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
                        if names.contains(&name) {
                            found.push(path);
                        }
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory | std::io::ErrorKind::PermissionDenied) => {}
                Err(e) => return Err(e).with_context(|| l!("読めません: {}", "Cannot read: {}", dir.display())),
            }
            Ok(found)
        };
        candidates.extend(matching(&support)?);
        match fs::read_dir(&support) {
            Ok(items) => {
                for item in items {
                    let item = item?;
                    if item.file_type()?.is_dir() {
                        candidates.extend(matching(&item.path())?);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| l!("読めません: {}", "Cannot read: {}", support.display())),
        }
        Ok(candidates.into_iter().find(|p| Self::has_xattr(p, c"com.apple.macl")))
    }

    fn has_xattr(path: &Path, name: &std::ffi::CStr) -> bool {
        let Ok(p) = CString::new(path.as_os_str().as_bytes()) else { return false };
        unsafe { libc::getxattr(p.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, 0) >= 0 }
    }

    /// 署名の entitlement にある com.apple.security.application-groups
    fn app_groups(app: &Path) -> Result<Vec<String>> {
        let output = Command::new("/usr/bin/codesign")
            .args(["-d", "--entitlements", "-", "--xml"])
            .arg(app)
            .output()
            .context(tr("codesign を実行できません", "Cannot run codesign"))?;
        // 未署名・entitlement なしでは何も出ない(グループも使えない)
        if !output.status.success() || output.stdout.is_empty() {
            return Ok(vec![]);
        }
        let ent = plist::Value::from_reader_xml(output.stdout.as_slice())
            .with_context(|| l!("entitlement を読めません: {}", "Cannot read the entitlements: {}", app.display()))?;
        Ok(ent
            .as_dictionary()
            .and_then(|d| d.get("com.apple.security.application-groups"))
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_string().map(str::to_string)).collect())
            .unwrap_or_default())
    }

    /// Dock を再起動して外したときは、その理由を返す
    pub fn disable_animation(&self, bundle_id: &str) -> Result<Option<String>> {
        let _lock = self.lock()?;
        let mut entries = self.load_entries()?;
        let i = entries.iter().position(|e| e.bundle_id == bundle_id).ok_or_else(|| anyhow!("{}", l!("未登録です: {bundle_id}", "Not registered: {bundle_id}")))?;
        let Some(anim) = entries[i].animation.clone() else { bail!("{}", l!("オンになっていません: {}", "Not enabled: {}", entries[i].display_name())) };
        let _dock = self.dock_lock()?;
        let warning = self.teardown_animation(&entries[i], &anim)?;
        entries[i].animation = None;
        self.save_entries(&entries)?;
        Ok(warning)
    }

    /// 元アプリにアイコンが付いているか(clone なら複製に付いているか)
    pub fn is_applied(&self, entry: &Entry) -> bool {
        self.target_path(entry).map(|p| Self::has_custom_icon(&p)).unwrap_or(false)
    }

    pub fn launch(&self, bundle_id: &str) -> Result<()> {
        let entries = self.load_entries()?;
        let entry = entries.iter().find(|e| e.bundle_id == bundle_id).ok_or_else(|| anyhow!("{}", l!("未登録です: {bundle_id}", "Not registered: {bundle_id}")))?;
        Self::registered_app_info(&self.target_path(entry)?, bundle_id)?;
        // Dock で動かしているときに本物を直接開くと、本物のタイルが別に出てしまう
        let target = match &entry.animation {
            Some(anim) => anim.launcher_path.clone(),
            None => self.target_path(entry)?,
        };
        // open(1) は LaunchServices の公開 CLI。単一インスタンス判定などの挙動を NSWorkspace 経由と揃えられる
        let output = Command::new("/usr/bin/open").arg(&target).output()?;
        if !output.status.success() {
            bail!(
                "{}", l!("起動に失敗 ({}): {} {}", "Failed to launch ({}): {} {}",
                output.status,
                target.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(())
    }

    pub fn reveal(&self, bundle_id: &str) -> Result<()> {
        let entries = self.load_entries()?;
        let entry = entries.iter().find(|e| e.bundle_id == bundle_id).ok_or_else(|| anyhow!("{}", l!("未登録です: {bundle_id}", "Not registered: {bundle_id}")))?;
        let target = self.target_path(entry)?;
        let status = Command::new("/usr/bin/open").arg("-R").arg(&target).status()?;
        if !status.success() {
            bail!("{}", l!("Finder で表示できません ({status}): {}", "Cannot reveal in Finder ({status}): {}", target.display()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("dockmorph-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn app(&self, id: &str, executable: &str) -> PathBuf {
            let app = self.0.join("Sample.app");
            fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
            fs::write(app.join("Contents/MacOS/main"), b"executable").unwrap();
            let mut info = plist::Dictionary::new();
            info.insert("CFBundleIdentifier".into(), id.into());
            info.insert("CFBundleExecutable".into(), executable.into());
            plist::Value::Dictionary(info).to_file_xml(app.join("Contents/Info.plist")).unwrap();
            app
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) { fs::remove_dir_all(&self.0).unwrap(); }
    }

    #[test]
    fn app_info_rejects_invalid_executables() {
        let fixture = Fixture::new();
        for executable in ["", ".", "..", "../Info.plist", "/bin/sh", "missing"] {
            let app = fixture.app("test.sample", executable);
            assert!(DockMorph::app_info(&app).is_err(), "{executable}");
        }
        let app = fixture.app("test.sample", "directory");
        fs::create_dir(app.join("Contents/MacOS/directory")).unwrap();
        assert!(DockMorph::app_info(&app).is_err());
        assert_eq!(DockMorph::app_info(&fixture.app("test.sample", "main")).unwrap().bundle_id, "test.sample");
    }

    #[test]
    fn mismatched_app_is_not_modified() {
        let fixture = Fixture::new();
        let source = fixture.app("test.replacement", "main");
        let dm = DockMorph { home: fixture.0.clone(), launchers: fixture.0.join("Launchers") };
        let mut entry = Entry {
            mode: Mode::InPlace, bundle_id: "test.original".into(), source_path: source.clone(),
            icon_path: fixture.0.join("missing.png"), fingerprint: "before".into(), animation: None,
        };
        dm.save_entries(&[entry.clone()]).unwrap();
        assert!(dm.sync_entry(&mut entry).unwrap_err().to_string().contains("different app from the registered one"));
        assert!(dm.change_image("test.original", &fixture.0.join("missing.png")).unwrap_err().to_string().contains("different app from the registered one"));
        assert!(dm.remove("test.original").unwrap_err().to_string().contains("different app from the registered one"));
        assert!(dm.launch("test.original").unwrap_err().to_string().contains("different app from the registered one"));
        assert!(dm.enable_animation("test.original", &fixture.0, false).err().unwrap().to_string().contains("different app from the registered one"));
        assert_eq!(dm.load_entries().unwrap(), vec![entry]);
        assert!(!source.join("Icon\r").exists());
        assert!(DockMorph::registered_app_info(&source, "test.replacement").is_ok());
    }

    #[test]
    fn stored_images_have_distinct_paths_and_preserve_contents() {
        let fixture = Fixture::new();
        let dm = DockMorph { home: fixture.0.clone(), launchers: fixture.0.join("Launchers") };
        let image = fixture.0.join("source.png");
        let mut stored = Vec::new();
        for n in 0..100u32 {
            let contents = n.to_le_bytes();
            fs::write(&image, contents).unwrap();
            let path = dm.store_image("test.sample", &image).unwrap();
            assert!(!stored.iter().any(|(old, _)| old == &path), "Saved path collision: {}", path.display());
            stored.push((path, contents));
        }
        for (path, contents) in stored {
            assert_eq!(fs::read(path).unwrap(), contents);
        }
    }

    #[test]
    fn clone_failure_preserves_existing_app() {
        let fixture = Fixture::new();
        let source = fixture.app("test.sample", "main");
        let dest = fixture.0.join("Apps/Sample.app");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("old-data"), b"preserved").unwrap();
        assert!(DockMorph::make_clone(&source, &dest, &fixture.0.join("missing.png")).is_err());
        assert_eq!(fs::read(dest.join("old-data")).unwrap(), b"preserved");
        assert_eq!(fs::read_dir(dest.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn unsafe_bundle_id_is_rejected() {
        let fixture = Fixture::new();
        let dm = DockMorph { home: fixture.0.clone(), launchers: fixture.0.join("Launchers") };
        for id in ["../escape", "/tmp/escape", "a/b", "..", "a/", "a\0b"] {
            assert!(DockMorph::app_info(&fixture.app(id, "main")).is_err(), "{id}");
            assert!(dm.store_image(id, &fixture.0.join("source.png")).is_err());
        }
        assert!(!fixture.0.join("Icons").exists());
    }

    #[test]
    fn retrying_pin_preserves_original_position() {
        let entry = Entry {
            mode: Mode::InPlace, bundle_id: "test.sample".into(), source_path: "/Sample.app".into(),
            icon_path: "/icon.png".into(), fingerprint: "1".into(), animation: None,
        };
        let before = DockMorph::app_tile("file:///Before.app/");
        let after = DockMorph::app_tile("file:///After.app/");
        let mut apps = vec![before.clone(), DockMorph::app_tile("file:///Sample.app/"), after.clone()];
        assert!(DockMorph::pin_tile(&mut apps, &entry, "file:///Launcher.app/", "file:///Sample.app/", "file:///Sample.app/"));
        assert!(!DockMorph::pin_tile(&mut apps, &entry, "file:///Launcher.app/", "file:///Sample.app/", "file:///Sample.app/"));
        assert_eq!(apps, vec![before, DockMorph::app_tile("file:///Launcher.app/"), after]);
    }

    #[test]
    fn adding_clone_preserves_unregistered_destination() {
        let fixture = Fixture::new();
        let source = fixture.app("test.sample", "main");
        let dm = DockMorph { home: fixture.0.clone(), launchers: fixture.0.join("Launchers") };
        let dest = fixture.0.join("Apps/Sample.app");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("user-data"), b"preserved").unwrap();
        let image = fixture.0.join("icon.png");
        fs::write(&image, DockMorph::app_icon_png(&source).unwrap()).unwrap();
        assert!(dm.add(&source, &image, true).is_err());
        assert_eq!(fs::read(dest.join("user-data")).unwrap(), b"preserved");
        assert!(dm.load_entries().unwrap().is_empty());
    }

    #[test]
    fn enabling_animation_preserves_unregistered_destination() {
        let fixture = Fixture::new();
        let source = fixture.app("test.sample", "main");
        let dm = DockMorph { home: fixture.0.clone(), launchers: fixture.0.join("Launchers") };
        let dest = dm.launchers.join("Sample.app");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("user-data"), b"preserved").unwrap();
        let entry = Entry {
            mode: Mode::InPlace, bundle_id: "test.sample".into(), source_path: source,
            icon_path: fixture.0.join("missing.png"), fingerprint: "1".into(), animation: None,
        };
        dm.save_entries(std::slice::from_ref(&entry)).unwrap();
        let template = fixture.0.join("Template.app");
        let plugin = template.join("Contents/PlugIns/DMAnimTile.docktileplugin/Contents/MacOS");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(plugin.join("DMAnimTile"), b"plugin").unwrap();
        assert!(dm.enable_animation("test.sample", &template, false).is_err());
        assert_eq!(fs::read(dest.join("user-data")).unwrap(), b"preserved");
        assert_eq!(dm.load_entries().unwrap(), vec![entry]);
    }

    #[test]
    fn sync_preserves_clone_destination_without_app_metadata() {
        let fixture = Fixture::new();
        let source = fixture.app("test.sample", "main");
        let dm = DockMorph { home: fixture.0.clone(), launchers: fixture.0.join("Launchers") };
        let image = fixture.0.join("icon.png");
        fs::write(&image, DockMorph::app_icon_png(&source).unwrap()).unwrap();
        let mut entry = Entry {
            mode: Mode::Clone, bundle_id: "test.sample".into(), source_path: source,
            icon_path: image, fingerprint: "old".into(), animation: None,
        };
        let clone = dm.clone_path(&entry).unwrap();
        fs::create_dir_all(&clone).unwrap();
        fs::write(clone.join("user-data"), b"preserved").unwrap();
        assert!(dm.sync_entry(&mut entry).is_err());
        assert_eq!(fs::read(clone.join("user-data")).unwrap(), b"preserved");
    }

    #[test]
    fn sync_does_not_replace_an_unrelated_clone() {
        let fixture = Fixture::new();
        let source = fixture.app("test.original", "main");
        let dm = DockMorph { home: fixture.0.clone(), launchers: fixture.0.join("Launchers") };
        let mut entry = Entry {
            mode: Mode::Clone, bundle_id: "test.original".into(), source_path: source,
            icon_path: fixture.0.join("missing.png"), fingerprint: "old".into(), animation: None,
        };
        let clone = dm.clone_path(&entry).unwrap();
        fs::create_dir_all(clone.join("Contents/MacOS")).unwrap();
        fs::write(clone.join("Contents/MacOS/main"), b"unrelated").unwrap();
        let mut info = plist::Dictionary::new();
        info.insert("CFBundleIdentifier".into(), "test.unrelated".into());
        info.insert("CFBundleExecutable".into(), "main".into());
        plist::Value::Dictionary(info).to_file_xml(clone.join("Contents/Info.plist")).unwrap();
        assert!(dm.sync_entry(&mut entry).unwrap_err().to_string().contains("different app from the registered one"));
        assert_eq!(fs::read(clone.join("Contents/MacOS/main")).unwrap(), b"unrelated");
    }
}
