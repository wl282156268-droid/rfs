//! 认出连上来的是哪台电脑，决定它能不能用某个名字。
//!
//! 以前服务器不认证本地端：谁都能连上来用任何名字，同名的新连接还会把原来的挤掉。现在：
//!
//! - 每台电脑有自己的身份（iroh 下是它的公钥；直连 QUIC 下是它的客户端证书指纹），由 rfs-net 给出。
//! - 服务器只接受**配对过**的身份。配对记录在 `<身份目录>/authorized`，一行一条：`<身份> <名字> <主人|->`。
//!   手动删掉一行就是取消配对（也可以用 `rfs-mounter unpair <名字>`）；文件每次有连接进来时都会重新读取。
//! - 第一次连接时凭一次性**配对口令**（连接码 / 连接地址里带着）完成配对。口令由 `rfs-mounter` 启动时
//!   或 `rfs-mounter pair` 生成，默认 10 分钟内有效，用过就作废。口令文件在 `<身份目录>/pair/` 下，
//!   文件名是口令的哈希（看到文件名也拿不到口令）。

use anyhow::{anyhow, Result};
use rfs_proto::{check_mount_name, hex32, parse_hex32, TOKEN_LEN};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 一条配对记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub id: [u8; 32],
    pub name: String,
    /// 这个名字的挂载点归谁（服务器上的用户名或 uid）；None = 用服务器的默认主人。
    pub owner: Option<String>,
}

pub struct Auth {
    dir: PathBuf,
    /// 同一进程里，“检查口令 + 写配对记录”串行做。
    lock: std::sync::Mutex<()>,
}

/// 配对失败的原因：文字会原样发给本地端显示给用户。
pub type Refuse = String;

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 服务器上的用户名 / uid 只允许这些字符（它会写进一行一条的配对文件）。
/// Windows 的账号还可以写成 `DOMAIN\alice`、`alice@corp.example`，所以也允许 `\` 和 `@`。
pub fn check_owner(s: &str) -> Result<()> {
    let ok = !s.is_empty()
        && s.len() <= 64
        && s != "-"
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '\\' | '@'));
    if ok {
        Ok(())
    } else {
        Err(anyhow!("用户名 {s:?} 不合法"))
    }
}

fn token_file_name(token: &[u8; TOKEN_LEN]) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, token);
    d.as_ref()[..16].iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(unix)]
fn open_private_append(p: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(p)
}

#[cfg(not(unix))]
fn open_private_append(p: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().create(true).append(true).open(p)
}

#[cfg(unix)]
fn create_private_new(p: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(p)
}

#[cfg(not(unix))]
fn create_private_new(p: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().create_new(true).write(true).open(p)
}

impl Auth {
    pub fn new(dir: &Path) -> Self {
        Self { dir: dir.to_path_buf(), lock: std::sync::Mutex::new(()) }
    }

    fn authorized_path(&self) -> PathBuf {
        self.dir.join("authorized")
    }

    fn pair_dir(&self) -> PathBuf {
        self.dir.join("pair")
    }

    /// 读出所有配对记录（格式不对的行跳过）。
    pub fn records(&self) -> Vec<Record> {
        let Ok(text) = std::fs::read_to_string(self.authorized_path()) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|l| {
                let l = l.trim();
                if l.is_empty() || l.starts_with('#') {
                    return None;
                }
                let mut it = l.split_whitespace();
                let id = parse_hex32(it.next()?)?;
                let name = it.next()?.to_string();
                check_mount_name(&name).ok()?;
                let owner = match it.next() {
                    None | Some("-") => None,
                    Some(o) => {
                        check_owner(o).ok()?;
                        Some(o.to_string())
                    }
                };
                Some(Record { id, name, owner })
            })
            .collect()
    }

    /// 生成一个一次性配对口令。`name`：只能配对这个名字（None = 本地端自己定）；`owner`：挂载点归谁。
    pub fn new_token(&self, name: Option<&str>, owner: Option<&str>, ttl: Duration) -> Result<[u8; TOKEN_LEN]> {
        if let Some(n) = name {
            check_mount_name(n).map_err(|e| anyhow!("名字 {n:?} 不合法：{e}"))?;
        }
        if let Some(o) = owner {
            check_owner(o)?;
        }
        let dir = self.pair_dir();
        std::fs::create_dir_all(&dir)?;
        self.sweep_expired();
        let mut token = [0u8; TOKEN_LEN];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut token)
            .map_err(|_| anyhow!("无法生成随机数"))?;
        let expires = now_secs() + ttl.as_secs();
        let mut f = create_private_new(&dir.join(token_file_name(&token)))?;
        writeln!(f, "{expires} {} {}", name.unwrap_or("-"), owner.unwrap_or("-"))?;
        f.sync_all()?;
        Ok(token)
    }

    /// 删掉过期的口令文件。
    fn sweep_expired(&self) {
        let Ok(rd) = std::fs::read_dir(self.pair_dir()) else { return };
        let now = now_secs();
        for e in rd.flatten() {
            let p = e.path();
            let expired = std::fs::read_to_string(&p)
                .ok()
                .and_then(|t| t.split_whitespace().next().and_then(|x| x.parse::<u64>().ok()))
                .map(|exp| exp < now)
                .unwrap_or(true);
            if expired {
                let _ = std::fs::remove_file(&p);
            }
        }
    }

    /// 这台电脑（`id`）能不能用这个名字。已经配对过就直接放行；否则凭口令配对（口令随即作废）。
    pub fn authorize(&self, id: &[u8; 32], name: &str, token: Option<&[u8; TOKEN_LEN]>) -> Result<Record, Refuse> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let all = self.records();
        if let Some(r) = all.iter().find(|r| &r.id == id && r.name == name) {
            return Ok(r.clone());
        }
        // 已经配对过的电脑换个新名字（比如共享第二个目录）：不用再配对，只要这个名字没被别的电脑占着；
        // 新名字的主人和这台电脑原来的一样
        let mine = all.iter().find(|r| &r.id == id);
        let taken = all.iter().any(|r| r.name == name && &r.id != id);
        if let (Some(m), None, false) = (mine, token, taken) {
            let rec = Record { id: *id, name: name.to_string(), owner: m.owner.clone() };
            self.append(&rec)?;
            return Ok(rec);
        }
        if taken {
            // 在用掉口令之前就拒绝：换个名字还能用同一个连接码
            return Err(format!("名字 {name:?} 已经配给了另一台电脑。换个名字（--name），或者在服务器上 rfs-mounter unpair {name} 后重新配对"));
        }
        let Some(token) = token else {
            return Err(format!(
                "这台电脑还没有和服务器配对（或配对已被取消），不能使用名字 {name:?}。\
                 请在服务器上运行 rfs-mounter pair，把它打印的连接码粘贴给 rfs-provider"
            ));
        };
        // 先把口令文件改名“占住”：同时到达的两个连接只有一个能用上同一个口令
        let path = self.pair_dir().join(token_file_name(token));
        let taken = path.with_extension(format!("used{}", std::process::id()));
        if std::fs::rename(&path, &taken).is_err() {
            return Err("配对口令无效或已经用过。请在服务器上运行 rfs-mounter pair 获取新的连接码".to_string());
        }
        let text = std::fs::read_to_string(&taken).unwrap_or_default();
        let _ = std::fs::remove_file(&taken);
        let mut it = text.split_whitespace();
        let expires = it.next().and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        let only_name = it.next().filter(|n| *n != "-").map(String::from);
        let owner = it.next().filter(|o| *o != "-" && check_owner(o).is_ok()).map(String::from);
        if expires < now_secs() {
            return Err("配对口令已过期。请在服务器上运行 rfs-mounter pair 获取新的连接码".to_string());
        }
        if let Some(n) = &only_name {
            if n != name {
                return Err(format!(
                    "这个连接码只能用于名字 {n:?}（你用的是 {name:?}）。去掉 --name，或者让服务器重新生成连接码"
                ));
            }
        }
        let rec = Record { id: *id, name: name.to_string(), owner };
        self.append(&rec)?;
        Ok(rec)
    }

    fn append(&self, rec: &Record) -> Result<(), Refuse> {
        let line = format!("{} {} {}\n", hex32(&rec.id), rec.name, rec.owner.as_deref().unwrap_or("-"));
        let written = std::fs::create_dir_all(&self.dir)
            .and_then(|_| open_private_append(&self.authorized_path()))
            .and_then(|mut f| f.write_all(line.as_bytes()).and_then(|_| f.sync_all()));
        if let Err(e) = written {
            tracing::warn!("无法保存配对记录：{e}");
            return Err("服务器无法保存配对记录，详情见服务器日志".to_string());
        }
        Ok(())
    }

    /// 取消用过这个名字的电脑的配对（连同它们的其他名字）。返回删掉了几条记录。
    pub fn unpair(&self, name: &str) -> Result<usize> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let p = self.authorized_path();
        let text = match std::fs::read_to_string(&p) {
            Ok(t) => t,
            Err(_) => return Ok(0),
        };
        // 用过这个名字的电脑整台取消（它的其他名字也一起取消），否则它还能用“换个新名字”重新连上
        let ids: Vec<String> = text
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .filter(|l| l.split_whitespace().nth(1) == Some(name))
            .filter_map(|l| l.split_whitespace().next().map(str::to_string))
            .collect();
        let mut kept = String::new();
        let mut removed = 0;
        for l in text.lines() {
            let id = l.split_whitespace().next().map(str::to_string);
            if !l.trim_start().starts_with('#') && id.map(|i| ids.contains(&i)).unwrap_or(false) {
                removed += 1;
            } else {
                kept.push_str(l);
                kept.push('\n');
            }
        }
        let tmp = p.with_extension("tmp");
        {
            let _ = std::fs::remove_file(&tmp);
            let mut f = create_private_new(&tmp)?;
            f.write_all(kept.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &p)?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rfs-auth-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn unknown_computer_is_refused_without_token() {
        let a = Auth::new(&tmpdir("a"));
        let e = a.authorize(&[1u8; 32], "alice", None).unwrap_err();
        assert!(e.contains("pair"), "{e}");
    }

    #[test]
    fn token_pairs_once_then_identity_is_enough() {
        let a = Auth::new(&tmpdir("b"));
        let t = a.new_token(None, Some("alice"), Duration::from_secs(600)).unwrap();
        let r = a.authorize(&[1u8; 32], "alice", Some(&t)).unwrap();
        assert_eq!(r.owner.as_deref(), Some("alice"));
        // 同一台电脑以后不需要口令
        assert!(a.authorize(&[1u8; 32], "alice", None).is_ok());
        // 换个新名字也行（主人不变）
        assert_eq!(a.authorize(&[1u8; 32], "alice2", None).unwrap().owner.as_deref(), Some("alice"));
        // 口令只能用一次：另一台电脑拿同一个口令不行
        assert!(a.authorize(&[2u8; 32], "mallory", Some(&t)).is_err());
        assert!(a.authorize(&[2u8; 32], "alice", None).is_err());
        // 另一台配对过的电脑也不能占用别人的名字
        let t2 = a.new_token(None, None, Duration::from_secs(600)).unwrap();
        a.authorize(&[2u8; 32], "bob", Some(&t2)).unwrap();
        assert!(a.authorize(&[2u8; 32], "alice", None).unwrap_err().contains("另一台"));
        // 拿着新口令也不行，而且口令没被用掉，换个名字还能用
        let t3 = a.new_token(None, None, Duration::from_secs(600)).unwrap();
        assert!(a.authorize(&[4u8; 32], "alice", Some(&t3)).unwrap_err().contains("另一台"));
        assert!(a.authorize(&[4u8; 32], "dave", Some(&t3)).is_ok());
    }

    #[test]
    fn token_bound_to_name_and_expiry() {
        let a = Auth::new(&tmpdir("c"));
        let t = a.new_token(Some("alice"), None, Duration::from_secs(600)).unwrap();
        let e = a.authorize(&[1u8; 32], "bob", Some(&t)).unwrap_err();
        assert!(e.contains("alice"), "{e}");
        // 名字不对的那次已经把口令用掉了
        assert!(a.authorize(&[1u8; 32], "alice", Some(&t)).is_err());
        let t = a.new_token(None, None, Duration::from_secs(0)).unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        assert!(a.authorize(&[1u8; 32], "x", Some(&t)).unwrap_err().contains("过期"));
        // 随便编的口令不行
        assert!(a.authorize(&[1u8; 32], "x", Some(&[7u8; TOKEN_LEN])).is_err());
    }

    #[test]
    fn unpair_and_file_format() {
        let dir = tmpdir("d");
        let a = Auth::new(&dir);
        let t = a.new_token(None, None, Duration::from_secs(600)).unwrap();
        a.authorize(&[3u8; 32], "carol", Some(&t)).unwrap();
        let text = std::fs::read_to_string(dir.join("authorized")).unwrap();
        assert_eq!(text, format!("{} carol -\n", "03".repeat(32)));
        // 手写的坏行、注释被跳过
        std::fs::write(dir.join("authorized"), format!("# c\nbad line\n{} carol -\n", "03".repeat(32))).unwrap();
        assert_eq!(a.records().len(), 1);
        a.authorize(&[3u8; 32], "carol2", None).unwrap();
        assert_eq!(a.unpair("carol").unwrap(), 2);
        assert!(a.authorize(&[3u8; 32], "carol", None).is_err());
        assert!(a.authorize(&[3u8; 32], "carol3", None).is_err());
        // 口令文件名不是口令本身
        let t = a.new_token(None, None, Duration::from_secs(600)).unwrap();
        let names: Vec<String> = std::fs::read_dir(dir.join("pair"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let raw: String = t.iter().map(|b| format!("{b:02x}")).collect();
        assert!(names.iter().all(|n| !n.contains(&raw)));
    }
}
