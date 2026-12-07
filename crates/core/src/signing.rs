//! 起動用アプリの署名に使う、この Mac だけの自己署名の証明書。
//!
//! 起動用アプリから開いたアプリに与えた許可(アクセシビリティ・画面収録など)を、macOS は起動用アプリの
//! designated requirement で記録する。ad-hoc 署名の要件は cdhash なので、起動用アプリを署名し直すたびに許可が外れていた。
//! 証明書で署名すると要件は「identifier と証明書のハッシュ」になり、中身を変えて署名し直しても変わらない(実測)。
//! 鍵を持たないアプリは同じ要件を満たせないので、要件を identifier だけにするより安全。
//! ただし鍵はユーザーのデータフォルダにあるので、同じユーザーで動くサンドボックス外のプロセスからは読める。
//!
//! 鍵は DockMorph 専用のキーチェーンに置き、ログインキーチェーンとキーチェーンの検索リストは変えない
//! (`security create-keychain` は検索リストに足すので、作った直後に元へ戻す)。

use anyhow::{bail, Context, Result};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SECURITY: &str = "/usr/bin/security";
const CODESIGN: &str = "/usr/bin/codesign";
const OPENSSL: &str = "/usr/bin/openssl";
const KEYCHAIN: &str = "launchers.keychain-db";
const CREATING: &str = "creating.keychain-db";
const COMMON_NAME: &str = "DockMorph Launcher Signing";

pub(crate) struct Signer {
    keychain: PathBuf,
    password: String,
    /// 証明書の SHA-1。codesign の -s に渡し、designated requirement の `certificate leaf = H"…"` にも出る
    hash: String,
}

impl Signer {
    /// `dir` の鍵を使う。まだ無ければ作る。呼び出し側は DockMorph のロックを持っていること(二重に作らないため)
    pub(crate) fn load_or_create(dir: &Path) -> Result<Signer> {
        let keychain = dir.join(KEYCHAIN);
        let password_path = dir.join("password");
        if !keychain.exists() {
            Self::create(dir, &password_path)?;
        }
        let password = fs::read_to_string(&password_path)
            .with_context(|| l!("署名用のキーチェーンのパスワードを読めません: {}", "Cannot read the signing keychain password: {}", password_path.display()))?;
        let password = password.trim().to_string();
        let signer = Signer { hash: String::new(), keychain, password };
        signer.unlock()?;
        let hash = signer.identity_hash()?;
        Ok(Signer { hash, ..signer })
    }

    /// この証明書で署名済みで、署名が有効か
    pub(crate) fn signed(&self, bundle: &Path) -> Result<bool> {
        if !output(Command::new(CODESIGN).arg("--verify").arg(bundle))?.status.success() {
            return Ok(false);
        }
        let out = output(Command::new(CODESIGN).args(["-d", "-r-"]).arg(bundle))?;
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)).to_lowercase();
        Ok(text.contains(&format!("certificate leaf = h\"{}\"", self.hash.to_lowercase())))
    }

    pub(crate) fn sign(&self, bundle: &Path) -> Result<()> {
        // 5 分で鍵がかかる設定にはしていないが、ほかの道具にロックされても署名できるよう毎回開ける
        self.unlock()?;
        run(Command::new(CODESIGN).args(["--force", "--keychain"]).arg(&self.keychain).args(["-s", &self.hash]).arg(bundle))
    }

    fn unlock(&self) -> Result<()> {
        run(Command::new(SECURITY).args(["unlock-keychain", "-p", &self.password]).arg(&self.keychain))
    }

    fn identity_hash(&self) -> Result<String> {
        // 自己署名なので「信頼されていない」と出るが、署名には使える。valid の一覧ではなく matching の行を読む
        let out = output(Command::new(SECURITY).args(["find-identity", "-p", "codesigning"]).arg(&self.keychain))?;
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().find(|l| l.contains(COMMON_NAME) && l.trim_start().starts_with("1)"));
        match line.and_then(|l| l.split_whitespace().nth(1)) {
            Some(hash) if hash.len() == 40 => Ok(hash.to_string()),
            _ => bail!("{}", l!("署名用のキーチェーンに証明書がありません: {}", "The signing keychain has no certificate: {}", self.keychain.display())),
        }
    }

    fn create(dir: &Path, password_path: &Path) -> Result<()> {
        fs::create_dir_all(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        let creating = dir.join(CREATING);
        // 前回の作成が途中で止まった残り
        if creating.exists() {
            fs::remove_file(&creating)?;
        }
        let mut bytes = [0u8; 24];
        fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let password: String = bytes.iter().map(|b| format!("{b:02x}")).collect();

        let work = dir.join("work");
        if work.exists() {
            fs::remove_dir_all(&work)?;
        }
        fs::create_dir(&work)?;
        fs::set_permissions(&work, fs::Permissions::from_mode(0o700))?;
        let (key, cert) = (work.join("key.pem"), work.join("cert.pem"));
        let result = (|| {
            run(Command::new(OPENSSL)
                .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "36500", "-subj"])
                .arg(format!("/CN={COMMON_NAME}"))
                .args(["-addext", "basicConstraints=critical,CA:false"])
                .args(["-addext", "keyUsage=critical,digitalSignature"])
                .args(["-addext", "extendedKeyUsage=critical,codeSigning"])
                .arg("-keyout")
                .arg(&key)
                .arg("-out")
                .arg(&cert))?;
            let search_list = Self::search_list()?;
            let created = run(Command::new(SECURITY).args(["create-keychain", "-p", &password]).arg(&creating));
            // 作れたかどうかに関わらず、検索リストを元に戻す
            run(Command::new(SECURITY).args(["list-keychains", "-d", "user", "-s"]).args(&search_list))?;
            created?;
            // 時間が経っても鍵をかけない
            run(Command::new(SECURITY).arg("set-keychain-settings").arg(&creating))?;
            run(Command::new(SECURITY).args(["unlock-keychain", "-p", &password]).arg(&creating))?;
            run(Command::new(SECURITY).arg("import").arg(&key).arg("-k").arg(&creating).args(["-T", CODESIGN]))?;
            run(Command::new(SECURITY).arg("import").arg(&cert).arg("-k").arg(&creating))?;
            // codesign が鍵を使うときに確認のダイアログを出さないようにする
            run(Command::new(SECURITY).args(["set-key-partition-list", "-S", "apple-tool:,apple:", "-s", "-k", &password]).arg(&creating))
        })();
        fs::remove_dir_all(&work)?;
        result.with_context(|| l!("起動用アプリの署名に使う証明書を作れません", "Cannot create the certificate for signing launcher apps"))?;
        fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(password_path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, password.as_bytes()))
            .with_context(|| l!("書き込めません: {}", "Cannot write: {}", password_path.display()))?;
        // パスワードを書いてから名前を変える。途中で止まっても、使えない半端なキーチェーンが残らない
        fs::rename(&creating, dir.join(KEYCHAIN))?;
        Ok(())
    }

    fn search_list() -> Result<Vec<String>> {
        let out = output(Command::new(SECURITY).args(["list-keychains", "-d", "user"]))?;
        if !out.status.success() {
            bail!("{}", l!("キーチェーンの検索リストを読めません: {}", "Cannot read the keychain search list: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).lines().map(|l| l.trim().trim_matches('"').to_string()).filter(|l| !l.is_empty()).collect())
    }
}

fn output(cmd: &mut Command) -> Result<Output> {
    cmd.output().with_context(|| l!("実行できません: {:?}", "Cannot run: {:?}", cmd.get_program()))
}

/// パスワードを含む引数を出さないよう、失敗時はプログラム名と終了状態・標準エラーだけを返す
fn run(cmd: &mut Command) -> Result<()> {
    let out = output(cmd)?;
    if !out.status.success() {
        bail!(
            "{}",
            l!("失敗 ({}): {:?} {}", "Failed ({}): {:?} {}", out.status, cmd.get_program(), String::from_utf8_lossy(&out.stderr).trim())
        );
    }
    Ok(())
}
