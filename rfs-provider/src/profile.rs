//! 记住每个目录上次是怎么连的：第一次在目录里运行 `rfs-provider rfs://…`，之后在这个目录里直接运行 `rfs-provider` 就行。
//! 存在 `~/.rfs/provider/<目录路径的哈希>.conf`，是几行 `键=值` 的纯文本，可以随时删掉（`rfs-provider --forget` 也行）。
//! 里面只有连接码 / 连接地址（服务器的公钥或证书指纹都是公开信息，不含一次性配对口令）和你给过的选项，没有任何密钥。

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// 连接码 `rfs1…`（iroh）或 `rfs://名字@主机:端口#指纹`（直连），都不含口令
    pub url: String,
    /// 共享目录（绝对路径）。
    pub root: String,
    pub exec_allow: Option<String>,
    pub exec_deny: Option<String>,
    pub exec_env: Option<String>,
    pub exec_max: Option<String>,
    pub ignore: Option<String>,
    pub exclude: Option<String>,
    /// `--mount-at`（只记 auto 以外的值）。
    pub mount_at: Option<String>,
}

/// FNV-1a 64 位。只用来给文件起名：和 Rust 版本无关，升级后仍然找得到。
pub fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 记录存放的目录：`~/.rfs/provider`。
pub fn default_dir() -> Option<PathBuf> {
    let vars = if cfg!(windows) { ["USERPROFILE", "HOME"] } else { ["HOME", "USERPROFILE"] };
    let home = vars.iter().find_map(|v| std::env::var_os(v))?;
    Some(PathBuf::from(home).join(".rfs").join("provider"))
}

fn file_in(dir: &Path, root: &Path) -> PathBuf {
    dir.join(format!("{:016x}.conf", fnv1a(&root.to_string_lossy())))
}

impl Profile {
    /// 还原成命令行参数：位置参数是连接地址和目录，后面跟着各个选项。
    pub fn to_args(&self) -> Vec<String> {
        let mut v = vec![self.url.clone(), self.root.clone()];
        for (flag, val) in [
            ("--exec-allow", &self.exec_allow),
            ("--exec-deny", &self.exec_deny),
            ("--exec-env", &self.exec_env),
            ("--exec-max", &self.exec_max),
            ("--ignore", &self.ignore),
            ("--exclude", &self.exclude),
            ("--mount-at", &self.mount_at),
        ] {
            if let Some(x) = val {
                v.push(flag.to_string());
                v.push(x.clone());
            }
        }
        v
    }

    fn render(&self) -> String {
        let mut s = String::from("# rfs-provider 记住的连接（可以直接删除这个文件）\n");
        s.push_str(&format!("root={}\nurl={}\n", self.root, self.url));
        for (k, v) in [
            ("exec_allow", &self.exec_allow),
            ("exec_deny", &self.exec_deny),
            ("exec_env", &self.exec_env),
            ("exec_max", &self.exec_max),
            ("ignore", &self.ignore),
            ("exclude", &self.exclude),
            ("mount_at", &self.mount_at),
        ] {
            if let Some(x) = v {
                s.push_str(&format!("{k}={x}\n"));
            }
        }
        s
    }

    fn parse(text: &str) -> Option<Profile> {
        let (mut url, mut root) = (None, None);
        let mut p = Profile {
            url: String::new(),
            root: String::new(),
            exec_allow: None,
            exec_deny: None,
            exec_env: None,
            exec_max: None,
            ignore: None,
            exclude: None,
            mount_at: None,
        };
        for line in text.lines() {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (k, v) = line.split_once('=')?;
            let v = v.to_string();
            match k {
                "url" => url = Some(v),
                "root" => root = Some(v),
                "exec_allow" => p.exec_allow = Some(v),
                "exec_deny" => p.exec_deny = Some(v),
                "exec_env" => p.exec_env = Some(v),
                "exec_max" => p.exec_max = Some(v),
                "ignore" => p.ignore = Some(v),
                "exclude" => p.exclude = Some(v),
                "mount_at" => p.mount_at = Some(v),
                _ => {} // 以后版本加的键，旧版本忽略
            }
        }
        p.url = url?;
        p.root = root?;
        Some(p)
    }
}

pub fn save_in(dir: &Path, root: &Path, p: &Profile) -> std::io::Result<()> {
    let text = p.render();
    // 值里有换行会让文件读不回来：不存
    if text.lines().count() != text.matches('\n').count() || p.url.contains('\n') || p.root.contains('\n') {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "值里含有换行"));
    }
    std::fs::create_dir_all(dir)?;
    let path = file_in(dir, root);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)
}

pub fn load_in(dir: &Path, root: &Path) -> Option<Profile> {
    let text = std::fs::read_to_string(file_in(dir, root)).ok()?;
    Profile::parse(&text)
}

pub fn forget_in(dir: &Path, root: &Path) -> bool {
    std::fs::remove_file(file_in(dir, root)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rfs-profile-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn save_load_forget_roundtrip() {
        let dir = tmp("rt");
        let root = Path::new("/home/me/proj");
        let p = Profile {
            url: format!("rfs://alice@host:7000#{}", "ab".repeat(32)),
            root: "/home/me/proj".into(),
            exec_allow: Some("*".into()),
            exec_deny: Some("rm,git".into()),
            exec_env: None,
            exec_max: Some("8".into()),
            ignore: None,
            exclude: Some("secrets".into()),
            mount_at: Some("name".into()),
        };
        assert!(load_in(&dir, root).is_none());
        save_in(&dir, root, &p).unwrap();
        assert_eq!(load_in(&dir, root), Some(p.clone()));
        // 不同目录互不影响
        assert!(load_in(&dir, Path::new("/home/me/other")).is_none());
        assert_eq!(
            p.to_args(),
            vec![
                p.url.clone(), "/home/me/proj".to_string(),
                "--exec-allow".into(), "*".into(),
                "--exec-deny".into(), "rm,git".into(),
                "--exec-max".into(), "8".into(),
                "--exclude".into(), "secrets".into(),
                "--mount-at".into(), "name".into(),
            ]
        );
        // 覆盖保存
        let mut q = p.clone();
        q.exec_allow = None;
        save_in(&dir, root, &q).unwrap();
        assert_eq!(load_in(&dir, root), Some(q));
        assert!(forget_in(&dir, root) && load_in(&dir, root).is_none());
        assert!(!forget_in(&dir, root));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_unreadable_and_newlines() {
        let dir = tmp("bad");
        let root = Path::new("/r");
        let p = Profile { url: "rfs://h".into(), root: "/r\nx".into(), exec_allow: None, exec_deny: None, exec_env: None, exec_max: None, ignore: None, exclude: None, mount_at: None };
        assert!(save_in(&dir, root, &p).is_err());
        // 缺少必需的键、格式错误：当作没有记录
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(file_in(&dir, root), "root=/r\n").unwrap();
        assert!(load_in(&dir, root).is_none());
        std::fs::write(file_in(&dir, root), "garbage without equals\n").unwrap();
        assert!(load_in(&dir, root).is_none());
        // 未知的键被忽略
        std::fs::write(file_in(&dir, root), "root=/r\nurl=rfs://h\nfuture=1\n").unwrap();
        assert!(load_in(&dir, root).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fnv_is_stable() {
        // 固定下来：这个值变了，用户已经记住的连接就找不到了
        assert_eq!(fnv1a(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a("a"), 0xaf63_dc4c_8601_ec8c);
    }
}
