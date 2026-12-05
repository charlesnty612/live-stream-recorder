//! 账号级上传互斥锁
//!
//! 用于防止多个进程同时使用同一账号上传时触发限流。
//! 当某个进程因限流进入等待状态时，会创建锁文件。
//! 其他进程检测到锁存在时会立即退出，避免继续触发限流。

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

/// 超过这个时间的锁文件视为异常退出（Ctrl+C、kill -9 不会运行 Drop）残留的僵尸锁。
/// 持锁进程只在限流重试的几分钟内持有它。
const STALE_AFTER: Duration = Duration::from_secs(30 * 60);

/// 锁文件里的持有者信息（M17）：`try_acquire` 失败时打出来，方便确认
/// 是哪个进程/哪台机器在持有，而不是只给一个路径让人去猜。
/// 旧版本锁文件是空的，读不到时字段为 `None`，不报错。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockHolder {
    /// 持有进程的 PID。
    pub pid: Option<u32>,
    /// 持有进程启动时的 Unix 秒（写锁时取的本机时间）。
    pub started_unix: Option<u64>,
    /// 持有进程所在机器的主机名。
    pub hostname: Option<String>,
    /// BUG-31: 唯一所有权令牌。release 前读回比对，防止误删其他进程重建的活锁。
    pub token: Option<String>,
}

impl LockHolder {
    /// 当前进程的持有者信息。
    fn current() -> Self {
        Self {
            pid: Some(std::process::id()),
            started_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs()),
            hostname: hostname(),
            token: None,
        }
    }

    fn serialize(&self) -> String {
        let mut out = String::new();
        if let Some(pid) = self.pid {
            out.push_str(&format!("pid={pid}\n"));
        }
        if let Some(started) = self.started_unix {
            out.push_str(&format!("started={started}\n"));
        }
        if let Some(hostname) = &self.hostname {
            out.push_str(&format!("hostname={hostname}\n"));
        }
        if let Some(token) = &self.token {
            out.push_str(&format!("token={token}\n"));
        }
        out
    }

    /// BUG-31: 附带本进程 acquire 时生成的唯一令牌。
    fn with_token(mut self, token: &str) -> Self {
        self.token = Some(token.to_string());
        self
    }

    /// 容错解析：行不是 `key=value` 或值解析失败时跳过该行，整份读不出
    /// 时返回全 `None`，不影响锁本身的判断。
    fn parse(content: &str) -> Self {
        let mut holder = Self::default();
        for line in content.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key {
                "pid" => holder.pid = value.parse().ok(),
                "started" => holder.started_unix = value.parse().ok(),
                "hostname" => holder.hostname = Some(value.to_string()),
                "token" => holder.token = Some(value.to_string()),
                _ => {}
            }
        }
        holder
    }
}

/// 主机名：不引新依赖，先读环境变量，没有再读 `/etc/hostname`，都没有时为 `None`。
fn hostname() -> Option<String> {
    if let Ok(hostname) = std::env::var("HOSTNAME")
        && !hostname.trim().is_empty()
    {
        return Some(hostname);
    }
    fs::read_to_string("/etc/hostname")
        .ok()
        .map(|hostname| hostname.trim().to_string())
        .filter(|hostname| !hostname.is_empty())
}

/// 锁文件的状态。`try_acquire` 与 `is_locked` 共用这一个分类（M17），
/// 两个入口在 mtime 不可读 / 时钟 skew 的分支上行为一致：
/// 记 warn 后按“可清理”处理（fail-open），而不是一个放行一个永久拦截。
#[derive(Debug, Clone, PartialEq, Eq)]
enum LockState {
    /// 没有锁文件。
    Missing,
    /// 锁在有效期内，附带已知的持有者信息（旧版空锁文件时为全 `None`）。
    Fresh(LockHolder),
    /// 锁已超过 [`STALE_AFTER`]，可以清理。
    Stale,
    /// mtime 读不出来，或锁文件时间在未来（时钟 skew / 文件系统异常）：
    /// 无法判断新旧，记 warn 后按可清理处理；一直按“被持有”算会让上传永久失败。
    Unknown(String),
}

/// 上传锁，用于账号级互斥
pub struct UploadLock {
    lock_path: PathBuf,
    acquired: bool,
    /// BUG-31: 本进程 acquire 时写入锁文件的唯一令牌。
    token: String,
}

impl UploadLock {
    /// 创建一个新的上传锁（基于账号凭证）
    ///
    /// # Arguments
    /// * `credential_id` - 账号标识符（如 cookie hash 或 uid）
    pub fn new(credential_id: &str) -> io::Result<Self> {
        let lock_dir = Self::get_lock_dir()?;
        fs::create_dir_all(&lock_dir)?;

        let lock_path = lock_dir.join(format!("biliup_upload_{}.lock", credential_id));

        Ok(Self {
            lock_path,
            acquired: false,
            token: format!("{:032x}", rand::random::<u128>()),
        })
    }

    /// 获取锁目录路径
    fn get_lock_dir() -> io::Result<PathBuf> {
        let base_dir = dirs::data_local_dir()
            .or_else(|| Some(std::env::temp_dir()))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "无法获取数据目录"))?;

        Ok(base_dir.join("biliup").join("locks"))
    }

    /// 尝试获取锁
    ///
    /// # Returns
    /// * `Ok(true)` - 成功获取锁
    /// * `Ok(false)` - 锁已被其他进程持有
    /// * `Err(_)` - 发生错误
    pub fn try_acquire(&mut self) -> io::Result<bool> {
        match self.classify() {
            LockState::Missing => {}
            stale @ (LockState::Stale | LockState::Unknown(_)) => {
                let reason = match &stale {
                    LockState::Stale => "过期锁".to_string(),
                    LockState::Unknown(r) => format!("时间无法判断（{r}）"),
                    _ => unreachable!(),
                };
                warn!("检测到{}，自动清理: {:?}", reason, self.lock_path);
                // BUG-31: 清理过期锁用「原子 rename 到隔离名」而非 remove_file。
                // 两个进程同时清理时，只有一个能 rename 成功；另一个 rename 失败后
                // 走 AlreadyExists 分支重新分类，看到对方刚建的活锁即放弃，
                // 杜绝互相删除刚创建的活锁导致并发上传。
                let stamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let quarantine = self.lock_path.with_extension(format!(
                    "stale-{}-{}.tmp",
                    std::process::id(),
                    stamp
                ));
                match fs::rename(&self.lock_path, &quarantine) {
                    Ok(_) => {
                        // 复核：隔离出来的必须仍是「过期」锁——用 mtime 判定，
                        // 不能用 token（两进程读到的 token 可能相同）。若期间已被
                        // 别的进程替换成刚建的活锁（mtime 很新），回滚 rename 并放弃。
                        let is_fresh_alive = fs::metadata(&quarantine)
                            .and_then(|meta| meta.modified())
                            .ok()
                            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                            // 只有「现在晚于修改时间、且未过期」才是刚建的活锁；
                            // mtime 在未来（时钟 skew）或读不到时按可清理处理。
                            .map(|elapsed| elapsed <= STALE_AFTER)
                            .unwrap_or(false);
                        if is_fresh_alive {
                            warn!("过期锁清理期间锁文件已被替换成活锁，回滚并放弃获取");
                            let _ = fs::rename(&quarantine, &self.lock_path);
                            return Ok(false);
                        }
                        let _ = fs::remove_file(&quarantine);
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        // 别的进程抢先清理/重建了，落到下面的 create_new 再判定。
                    }
                    Err(error) => return Err(error),
                }
            }
            LockState::Fresh(holder) => {
                warn!(
                    "检测到其他进程正在使用该账号上传（锁文件: {:?}，持有者: {:?}）",
                    self.lock_path, holder
                );
                return Ok(false);
            }
        }

        // 尝试创建锁文件
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.lock_path)
        {
            Ok(mut file) => {
                if let Err(error) = file.write_all(
                    LockHolder::current()
                        .with_token(&self.token)
                        .serialize()
                        .as_bytes(),
                ) {
                    warn!(%error, path = ?self.lock_path, "写入上传锁持有者信息失败，回滚锁文件");
                    drop(file);
                    let _ = fs::remove_file(&self.lock_path);
                    return Err(error);
                }
                info!("成功获取上传锁: {:?}", self.lock_path);
                self.acquired = true;
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let holder = self.read_holder().unwrap_or_default();
                warn!(
                    "上传锁已被其他进程抢先获取（锁文件: {:?}，持有者: {:?}）",
                    self.lock_path, holder
                );
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// 释放锁
    pub fn release(&mut self) -> io::Result<()> {
        if self.acquired && self.lock_path.exists() {
            // BUG-31: 释放前读回令牌并比对，只有锁仍是本进程创建的那一把才删，
            // 避免过期清理后原进程退出误删其他进程刚建的活锁（TOCTOU）。
            match self.read_holder() {
                Some(holder) => match holder.token.as_deref() {
                    Some(token) if token == self.token.as_str() => {
                        // 本进程创建的锁，正常删除。
                        fs::remove_file(&self.lock_path)?;
                        info!("释放上传锁: {:?}", self.lock_path);
                    }
                    None => {
                        // 读到文件但无令牌：旧版本残留 / 写失败遗留 / 外部破坏，
                        // 没有有效所有者，不删会卡到 30 分钟过期阻塞上传，按无主锁清理。
                        warn!("上传锁无所有权令牌，按无主锁清理: {:?}", self.lock_path);
                        fs::remove_file(&self.lock_path)?;
                    }
                    Some(_) => {
                        // 别人的活锁（令牌不匹配），拒绝删除以免误删。
                        warn!(
                            "上传锁令牌不匹配（锁: {:?}），疑似已被清理并重建，拒绝删除以免误删活锁",
                            self.lock_path
                        );
                    }
                },
                None => {
                    // 读失败（共享冲突 / 权限）：绝不删除，避免误删他进程活锁。
                    warn!("读取上传锁失败，跳过释放以免误删活锁: {:?}", self.lock_path);
                }
            }
            self.acquired = false;
        }
        Ok(())
    }

    /// 检查锁是否被持有（不尝试获取）。与 [`Self::try_acquire`] 共用
    /// [`LockState`] 分类：超过 [`STALE_AFTER`] 的残留锁不算被持有，
    /// mtime 不可读 / 时间在未来的锁也按可清理算（记 warn），否则它会让
    /// 之后的每次上传都直接报错。
    pub fn is_locked(&self) -> bool {
        match self.classify() {
            LockState::Fresh(_) => true,
            LockState::Missing | LockState::Stale => false,
            LockState::Unknown(reason) => {
                warn!(
                    "锁文件时间无法判断（{}），本次不按“被持有”处理: {:?}",
                    reason, self.lock_path
                );
                false
            }
        }
    }

    /// 读锁文件里的持有者信息；读不到（旧版空锁文件）时返回全 `None`。
    pub fn holder(&self) -> LockHolder {
        self.read_holder().unwrap_or_default()
    }

    /// 区分「读到但无令牌」与「读失败」：前者可能是旧版/写失败的残留锁，后者
    /// 可能是共享冲突（Windows 下他进程持锁）或权限问题，release 时对读失败
    /// 一律不删，否则会重新引入误删活锁（BUG-31）。
    fn read_holder(&self) -> Option<LockHolder> {
        fs::read_to_string(&self.lock_path)
            .ok()
            .map(|content| LockHolder::parse(&content))
    }

    /// 锁文件状态分类：`try_acquire` 与 `is_locked` 共用。
    fn classify(&self) -> LockState {
        let Ok(metadata) = fs::metadata(&self.lock_path) else {
            return LockState::Missing;
        };
        let Ok(modified) = metadata.modified() else {
            return LockState::Unknown("无法读取 mtime".to_string());
        };
        match SystemTime::now().duration_since(modified) {
            Ok(elapsed) if elapsed > STALE_AFTER => LockState::Stale,
            Ok(_) => LockState::Fresh(self.read_holder().unwrap_or_default()),
            Err(error) => LockState::Unknown(format!(
                "锁文件 mtime 在未来（时钟 skew）：{error}"
            )),
        }
    }

    /// 获取锁文件路径（用于提示用户手动清理残留锁文件）
    pub fn path(&self) -> &Path {
        &self.lock_path
    }
}

impl Drop for UploadLock {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lock_acquire_and_release() {
        let mut lock1 = UploadLock::new("test_account").unwrap();

        // 第一个锁应该能获取成功
        assert!(lock1.try_acquire().unwrap());

        // 第二个锁应该获取失败
        let mut lock2 = UploadLock::new("test_account").unwrap();
        assert!(!lock2.try_acquire().unwrap());

        // 释放第一个锁
        lock1.release().unwrap();

        // 现在第二个锁应该能获取成功
        assert!(lock2.try_acquire().unwrap());

        lock2.release().unwrap();
    }

    /// 被强杀（Ctrl+C / kill -9）的进程不会运行 Drop，锁文件会残留；超过过期时间的
    /// 残留锁不能让之后的每一次上传都直接报错退出。
    #[test]
    fn stale_lock_file_does_not_block_new_uploads() {
        let lock = UploadLock::new(&format!("stale_test_{}", std::process::id())).unwrap();

        let file = fs::File::create(lock.path()).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(31 * 60))
            .unwrap();
        drop(file);
        let stale = lock.is_locked();

        let file = fs::File::create(lock.path()).unwrap();
        file.set_modified(SystemTime::now()).unwrap();
        drop(file);
        let fresh = lock.is_locked();

        fs::remove_file(lock.path()).unwrap();
        assert!(
            !stale,
            "a lock older than the stale threshold must be ignored"
        );
        assert!(fresh, "a recent lock must still block");
        assert!(!lock.is_locked());
    }

    /// mtime 在未来（时钟 skew / 文件系统时间异常）的锁不能永久拦截上传：
    /// `is_locked` 与 `try_acquire` 都按可清理处理，行为一致。
    #[test]
    fn future_mtime_lock_is_treated_as_stale_by_both_entries() {
        let lock = UploadLock::new(&format!("future_test_{}", std::process::id())).unwrap();
        let file = fs::File::create(lock.path()).unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(60 * 60))
            .unwrap();
        drop(file);
        assert!(
            !lock.is_locked(),
            "mtime 在未来的锁不能按“被持有”算，否则上传永久失败"
        );
        let mut lock = lock;
        assert!(
            lock.try_acquire().unwrap(),
            "mtime 在未来的锁应可清理后重新获取"
        );
        lock.release().unwrap();
    }

    /// 锁文件里写了 PID + 启动时间 + 主机名，别的进程能读出来；
    /// `try_acquire` 失败时日志里打出的就是这份持有者信息。
    #[test]
    fn holder_info_is_written_and_readable() {
        let mut lock1 = UploadLock::new(&format!("holder_test_{}", std::process::id())).unwrap();
        assert!(lock1.try_acquire().unwrap());
        let holder = lock1.holder();
        assert_eq!(holder.pid, Some(std::process::id()));
        assert!(
            holder.started_unix.is_some(),
            "应写启动时间，方便判断持有进程是不是僵尸"
        );
        // 主机名在容器里也应可读（环境变量或 /etc/hostname），读不到也不拦。
        let _ = holder.hostname;

        let mut lock2 = UploadLock::new(&format!("holder_test_{}", std::process::id())).unwrap();
        assert!(!lock2.try_acquire().unwrap());
        assert_eq!(lock2.holder().pid, Some(std::process::id()));
        lock1.release().unwrap();
    }

    #[test]
    fn test_lock_path() {
        let lock = UploadLock::new("test_account").unwrap();

        let path_str = lock.path().to_string_lossy().to_string();
        assert!(path_str.ends_with("biliup_upload_test_account.lock"));
    }

    /// BUG-31：原持有者的 release() 不得删除已被其他进程清理并重建的活锁。
    #[test]
    fn release_does_not_delete_a_recreated_lock() {
        let id = format!("token_test_{}", std::process::id());
        let mut lock1 = UploadLock::new(&id).unwrap();
        assert!(lock1.try_acquire().unwrap());

        // 模拟进程 B：清理旧锁并重新获取（拿到不同令牌）。
        fs::remove_file(lock1.path()).unwrap();
        let mut lock2 = UploadLock::new(&id).unwrap();
        assert!(lock2.try_acquire().unwrap());
        let path = lock2.path().to_path_buf();

        // 进程 A 退出时 release：令牌不匹配，必须保留 B 的活锁。
        lock1.release().unwrap();
        assert!(
            path.exists(),
            "A 的 release 不得误删 B 重建的活锁（TOCTOU）"
        );

        lock2.release().unwrap();
        assert!(!path.exists(), "持有者本人 release 应正常删除自己的锁");
    }

    /// BUG-31 回归：写令牌失败遗留的无令牌锁不能在 release 时残留到过期。
    #[test]
    fn release_cleans_tokenless_lock() {
        let id = format!("tokenless_test_{}", std::process::id());
        let mut lock = UploadLock::new(&id).unwrap();
        assert!(lock.try_acquire().unwrap());
        // 模拟旧版本 / 写令牌失败遗留：清空锁文件内容。
        fs::write(lock.path(), b"").unwrap();
        lock.release().unwrap();
        assert!(
            !lock.path().exists(),
            "无令牌锁必须被清理，不能残留到 30 分钟过期阻塞上传"
        );
    }

    /// BUG-31: 两个进程同时清理同一过期锁，不能都拿到锁（否则并发上传触发限流）。
    #[test]
    fn concurrent_stale_cleanup_only_one_wins() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let id = format!("race_stale_{}", std::process::id());
        let seed = UploadLock::new(&id).unwrap();
        // 先造一把过期锁。
        let file = fs::File::create(seed.path()).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(31 * 60))
            .unwrap();
        drop(file);

        let wins = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let id = id.clone();
            let wins = wins.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let mut lock = UploadLock::new(&id).unwrap();
                barrier.wait(); // 尽量同时进入 try_acquire
                if lock.try_acquire().unwrap() {
                    wins.fetch_add(1, Ordering::SeqCst);
                    lock.release().unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(
            wins.load(Ordering::SeqCst),
            1,
            "同一过期锁的并发清理只能有一个成功获取"
        );
        let _ = fs::remove_file(seed.path());
    }

    /// BUG-31 回归：读失败（如他进程持有导致共享冲突）时绝不删除锁文件。
    #[test]
    fn release_does_not_delete_unreadable_lock() {
        let id = format!("unreadable_test_{}", std::process::id());
        let mut lock = UploadLock::new(&id).unwrap();
        let _ = fs::remove_file(lock.path());
        // 用目录占位：read_to_string 会失败（Is a directory），模拟读失败。
        fs::create_dir_all(lock.path()).unwrap();
        lock.acquired = true;
        lock.release().unwrap();
        assert!(lock.path().is_dir(), "读失败的锁不能被删除");
        fs::remove_dir(lock.path()).unwrap();
    }
}
