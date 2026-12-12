//! 同路径挂载（Linux / macOS 服务器）：决定一个名字能不能挂在和本地相同的绝对路径上，以及要新建哪些目录。
//!
//! 本地导出目录的路径来自对端（`Hello.local_root`），不能信任：它决定了服务器上哪个位置会出现一个“内容由对端提供”的目录，
//! 挂错地方就是在服务器上放了一份别人控制的文件（比如 /etc 下的配置目录）。所以只在下面这些情况下才用同路径：
//!
//! - 是普通的绝对路径：以 `/` 开头，没有 `.`、`..`、控制字符，**没有以 `.` 开头的一段**（挡住 `~/.config`、`~/.ssh` 这类
//!   会被程序自动读取的目录），至少两层；
//! - 不和挂载根目录、也不和别的名字的挂载点重叠（相同、在里面或包含它都不行）；
//! - 路径上已经存在的部分：符号链接只跟随属于 root 的（管理员建的，比如有的系统 /home → /var/home）；
//!   路径本身已经存在时，必须是空目录、不是挂载点、属于主人或 root；
//! - 要新建目录时，最深的已存在的上级目录必须属于这个名字的主人，或者就是允许的位置（默认 `/Users`、`/home`，
//!   `RFS_SAME_PATH_ROOTS` 可改），或者是 `/` 而要新建的正是允许的位置本身（比如 Linux 上第一次建 `/Users`，需要 root）。
//!
//! 做不到时返回原因（中文，会写进日志、发给本地端），调用方按 `--mount-at` 决定退回 `<挂载根目录>/<名字>` 还是拒绝。
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// 同路径挂载的计划：最终挂载点，以及要按顺序新建的目录（`chown`：建好后交给主人）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub path: PathBuf,
    pub create: Vec<(PathBuf, bool)>,
}

/// 检查需要的信息。
pub struct Want<'a> {
    pub local_root: &'a str,
    pub local_win: bool,
    pub owner_uid: u32,
    /// 挂载根目录（已规范化）。
    pub root: &'a Path,
    /// 别的名字已经在用的挂载点。
    pub taken: &'a [PathBuf],
    /// 允许新建目录的位置（`RFS_SAME_PATH_ROOTS`）。
    pub allowed: &'a [PathBuf],
    /// rfs-mounter 以 root 运行（新建的目录要交给主人）。
    pub am_root: bool,
    /// 本地导出目录的 (设备号, inode)，(0, 0) = 不知道。已有的目标和它相同，说明两端在同一台机器上、
    /// 目标就是源目录本身：挂上去本地端会读到自己的挂载（死锁），必须退回。
    pub source_id: (u64, u64),
}

/// 默认允许新建目录的位置：macOS 的用户目录在 /Users，Linux 在 /home。
pub const DEFAULT_ROOTS: &str = "/Users:/home";

/// 读 `RFS_SAME_PATH_ROOTS`（冒号分隔的绝对路径）。存在的就规范化（解析掉符号链接）。
pub fn allowed_roots() -> Vec<PathBuf> {
    let v = std::env::var("RFS_SAME_PATH_ROOTS").unwrap_or_else(|_| DEFAULT_ROOTS.to_string());
    parse_roots(&v)
}

pub fn parse_roots(v: &str) -> Vec<PathBuf> {
    v.split(':')
        .map(str::trim)
        .filter(|s| s.starts_with('/') && *s != "/")
        .map(|s| std::fs::canonicalize(s).unwrap_or_else(|_| PathBuf::from(s)))
        .collect()
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// 检查本地路径的写法，返回规范化后的路径（只有根和普通的一段段）。
pub fn normalize(local_root: &str) -> Result<PathBuf, String> {
    if !local_root.starts_with('/') {
        return Err(format!("本地路径 {local_root:?} 不是 / 开头的绝对路径"));
    }
    if local_root.len() > 1024 || local_root.chars().any(|c| c.is_control()) {
        return Err("本地路径太长或含有控制字符".into());
    }
    let mut out = PathBuf::from("/");
    let mut depth = 0;
    for c in Path::new(local_root).components() {
        match c {
            Component::RootDir => {}
            Component::Normal(s) => {
                let s = s.to_str().ok_or("本地路径不是合法的 UTF-8")?;
                if s.starts_with('.') {
                    return Err(format!("本地路径 {local_root} 里有以 . 开头的一段（{s}），这种目录不同路径挂载"));
                }
                out.push(s);
                depth += 1;
            }
            _ => return Err(format!("本地路径 {local_root} 里有 . 或 ..")),
        }
    }
    if depth < 2 {
        return Err(format!("本地路径 {local_root} 太浅（至少要两层，比如 /Users/名字）"));
    }
    Ok(out)
}

/// Linux：`p` 现在是不是一个挂载点（读 /proc/self/mountinfo，不碰 `p` 本身：残留的 FUSE 挂载会让 stat 一直卡住）。
#[cfg(target_os = "linux")]
pub fn is_mount_point(p: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let want = p.as_os_str().as_bytes();
    std::fs::read_to_string("/proc/self/mountinfo")
        .map(|m| m.lines().any(|l| l.split(' ').nth(4).map(|x| unescape_mountinfo(x).as_slice() == want).unwrap_or(false)))
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn unescape_mountinfo(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

#[cfg(not(target_os = "linux"))]
pub fn is_mount_point(_p: &Path) -> bool {
    false
}

/// 算出同路径挂载的计划，做不到就返回原因。只读文件系统的信息，不新建任何东西。
pub fn plan(w: &Want) -> Result<Plan, String> {
    if w.local_win {
        return Err(format!("你的电脑是 Windows（{}），和服务器的路径写法不同", w.local_root));
    }
    let literal = normalize(w.local_root)?;
    check_overlap(&literal, w)?;
    if is_mount_point(&literal) {
        return Err(format!(
            "{} 已经是一个挂载点（可能是上次异常退出留下的，可执行 fusermount3 -u {} 清理）",
            literal.display(),
            literal.display()
        ));
    }

    // 一层层往下走，找到最深的已存在的目录
    let comps: Vec<_> = literal.components().skip(1).map(|c| c.as_os_str().to_owned()).collect();
    let mut cur = PathBuf::from("/");
    let mut i = 0;
    while i < comps.len() {
        let next = cur.join(&comps[i]);
        match std::fs::symlink_metadata(&next) {
            Ok(md) if md.file_type().is_symlink() => {
                if md.uid() != 0 {
                    return Err(format!("{} 是符号链接，而且不属于 root，不跟随", next.display()));
                }
                let real = std::fs::canonicalize(&next).map_err(|e| format!("{} 解析不了：{e}", next.display()))?;
                if !real.is_dir() {
                    return Err(format!("{} 指向的不是目录", next.display()));
                }
                cur = real;
            }
            Ok(md) if md.is_dir() => cur = next,
            Ok(_) => return Err(format!("服务器上 {} 已存在，而且不是目录", next.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("服务器上 {} 读不了：{e}", next.display())),
        }
        i += 1;
    }
    let mut full = cur.clone();
    for c in &comps[i..] {
        full.push(c);
    }
    if full != literal {
        // 经过了符号链接：真正的位置也不能和别的挂载重叠
        check_overlap(&full, w)?;
    }

    if i == comps.len() {
        // 路径已经存在：只能挂在一个空目录上
        let md = std::fs::metadata(&full).map_err(|e| format!("{} 读不了：{e}", full.display()))?;
        if w.source_id != (0, 0) && (md.dev(), md.ino()) == w.source_id {
            return Err(format!("服务器上的 {} 就是你电脑上的源目录本身（两端在同一台机器上），不能挂在它上面", full.display()));
        }
        if md.uid() != w.owner_uid && md.uid() != 0 {
            return Err(format!("服务器上 {} 已存在，属于别的用户", full.display()));
        }
        if let Some(parent) = full.parent() {
            if std::fs::metadata(parent).map(|p| p.dev() != md.dev()).unwrap_or(false) {
                return Err(format!("服务器上 {} 已经是一个挂载点", full.display()));
            }
        }
        let empty = std::fs::read_dir(&full)
            .map_err(|e| format!("{} 读不了：{e}", full.display()))?
            .next()
            .is_none();
        if !empty {
            return Err(format!("服务器上 {} 已存在，而且不是空目录（同一台机器上，这往往就是你的源目录本身）", full.display()));
        }
        return Ok(Plan { path: full, create: Vec::new() });
    }

    // 要新建目录：看最深的已存在的上级目录
    let first_new = cur.join(&comps[i]);
    let owner_ok = cur != Path::new("/")
        && std::fs::metadata(&cur).map(|m| m.uid() == w.owner_uid).unwrap_or(false);
    let in_allowed = w.allowed.iter().any(|a| a == &cur);
    let new_allowed = cur == Path::new("/") && w.allowed.iter().any(|a| a == &first_new);
    if !(owner_ok || in_allowed || new_allowed) {
        return Err(format!(
            "要在 {} 里新建目录，但它不属于这个名字的主人（uid {}），也不是允许的位置（{}，可用 RFS_SAME_PATH_ROOTS 修改）",
            cur.display(),
            w.owner_uid,
            w.allowed.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("、")
        ));
    }
    let mut create = Vec::new();
    let mut p = cur;
    for c in &comps[i..] {
        p.push(c);
        // 允许的位置本身（比如新建的 /Users）归 root；其余交给主人
        let is_allowed_root = w.allowed.iter().any(|a| a == &p);
        create.push((p.clone(), w.am_root && !is_allowed_root));
    }
    Ok(Plan { path: full, create })
}

fn check_overlap(p: &Path, w: &Want) -> Result<(), String> {
    if overlaps(p, w.root) {
        return Err(format!("{} 和挂载根目录 {} 重叠", p.display(), w.root.display()));
    }
    if let Some(t) = w.taken.iter().find(|t| overlaps(p, t)) {
        return Err(format!("{} 和另一个名字的挂载点 {} 重叠", p.display(), t.display()));
    }
    Ok(())
}

/// 按计划新建目录。失败时删掉这次建的，返回原因（权限不够时附上管理员要执行的命令）。返回建好的目录（按新建顺序）。
pub fn create_dirs(plan: &Plan, owner_uid: u32, owner_gid: u32, owner_desc: &str) -> Result<Vec<PathBuf>, String> {
    use std::os::unix::fs::DirBuilderExt;
    let mut made: Vec<PathBuf> = Vec::new();
    for (p, chown) in &plan.create {
        let r = std::fs::DirBuilder::new().mode(0o755).create(p).and_then(|_| {
            made.push(p.clone());
            if *chown {
                std::os::unix::fs::chown(p, Some(owner_uid), Some(owner_gid))
            } else {
                Ok(())
            }
        });
        if let Err(e) = r {
            for m in made.iter().rev() {
                let _ = std::fs::remove_dir(m);
            }
            let hint = if matches!(e.kind(), std::io::ErrorKind::PermissionDenied) || e.raw_os_error() == Some(libc::EROFS) {
                format!(
                    "；想用同路径，可以请管理员执行一次：sudo mkdir -p {} && sudo chown {} {}",
                    plan.path.display(),
                    owner_desc,
                    plan.path.display()
                )
            } else {
                String::new()
            };
            return Err(format!("新建 {} 失败：{e}{hint}", p.display()));
        }
    }
    Ok(made)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rfs-samepath-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    fn me() -> u32 {
        unsafe { libc::geteuid() }
    }

    #[test]
    fn normalize_rules() {
        assert_eq!(normalize("/Users/coffee/proj").unwrap(), PathBuf::from("/Users/coffee/proj"));
        assert_eq!(normalize("/Users//coffee/proj/").unwrap(), PathBuf::from("/Users/coffee/proj"));
        assert!(normalize("C:\\Users\\x").is_err());
        assert!(normalize("relative/x").is_err());
        assert!(normalize("/a/../etc").is_err());
        assert!(normalize("/home/x/.config/systemd").is_err());
        assert!(normalize("/home").is_err());
        assert!(normalize("/home/a\nb").is_err());
    }

    #[test]
    fn plans_new_dirs_under_owned_dir() {
        let b = base("own");
        let root = b.join("rfsroot");
        std::fs::create_dir_all(&root).unwrap();
        let local = b.join("work/proj");
        let lr = local.to_string_lossy().into_owned();
        let w = Want { local_root: &lr, local_win: false, owner_uid: me(), root: &root, taken: &[], allowed: &[], am_root: false, source_id: (0, 0) };
        let p = plan(&w).unwrap();
        assert_eq!(p.path, local);
        assert_eq!(p.create, vec![(b.join("work"), false), (local.clone(), false)]);
        let made = create_dirs(&p, me(), 0, "me").unwrap();
        assert_eq!(made.len(), 2);
        assert!(local.is_dir());
        // 已存在的空目录可以直接用；不空就不行
        assert_eq!(plan(&w).unwrap().create, vec![]);
        // 空目录但就是本地端的源目录（同一台机器）：不行
        let md = std::fs::metadata(&local).unwrap();
        let same = Want { source_id: (md.dev(), md.ino()), ..w };
        assert!(plan(&same).unwrap_err().contains("源目录本身"));
        std::fs::write(local.join("f"), "x").unwrap();
        assert!(plan(&w).unwrap_err().contains("不是空目录"));
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn refuses_other_owner_and_overlap() {
        let b = base("deny");
        let root = b.join("rfsroot");
        std::fs::create_dir_all(&root).unwrap();
        let lr = b.join("x/proj").to_string_lossy().into_owned();
        // 上级目录不属于主人，也不是允许的位置
        let w = Want { local_root: &lr, local_win: false, owner_uid: me() + 1, root: &root, taken: &[], allowed: &[], am_root: false, source_id: (0, 0) };
        assert!(plan(&w).unwrap_err().contains("不属于这个名字的主人"));
        // 是允许的位置就可以
        let allowed = vec![b.clone()];
        let w2 = Want { allowed: &allowed, ..w };
        assert_eq!(plan(&w2).unwrap().path, b.join("x/proj"));
        // 和挂载根目录重叠
        let lr3 = root.join("a/b").to_string_lossy().into_owned();
        let w3 = Want { local_root: &lr3, owner_uid: me(), ..w2 };
        assert!(plan(&w3).unwrap_err().contains("挂载根目录"));
        // 和别的名字的挂载点重叠
        let taken = vec![b.join("x")];
        let w4 = Want { local_root: &lr, owner_uid: me(), taken: &taken, ..w3 };
        assert!(plan(&w4).unwrap_err().contains("另一个名字"));
        // Windows 本地
        let w5 = Want { local_root: "C:\\Users\\a\\p", local_win: true, taken: &[], ..w4 };
        assert!(plan(&w5).unwrap_err().contains("Windows"));
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn symlink_rules() {
        let b = base("link");
        let root = b.join("rfsroot");
        std::fs::create_dir_all(b.join("real")).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(b.join("real"), b.join("ln")).unwrap();
        let lr = b.join("ln/proj").to_string_lossy().into_owned();
        let w = Want { local_root: &lr, local_win: false, owner_uid: me(), root: &root, taken: &[], allowed: &[], am_root: false, source_id: (0, 0) };
        let r = plan(&w);
        if me() == 0 {
            // root 建的符号链接：跟随，挂在真正的位置
            assert_eq!(r.unwrap().path, b.join("real/proj"));
        } else {
            assert!(r.unwrap_err().contains("符号链接"));
        }
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn root_dir_only_for_allowed() {
        // 在 / 下新建：只有允许的位置本身可以（这里只检查计划，不真的建）
        let root = PathBuf::from("/nonexistent-rfs-root");
        let allowed = vec![PathBuf::from("/RfsSamePathTestRoot")];
        let w = Want {
            local_root: "/RfsSamePathTestRoot/coffee/proj",
            local_win: false,
            owner_uid: 4242,
            root: &root,
            taken: &[],
            allowed: &allowed,
            am_root: true,
            source_id: (0, 0),
        };
        let p = plan(&w).unwrap();
        assert_eq!(
            p.create,
            vec![
                (PathBuf::from("/RfsSamePathTestRoot"), false),
                (PathBuf::from("/RfsSamePathTestRoot/coffee"), true),
                (PathBuf::from("/RfsSamePathTestRoot/coffee/proj"), true),
            ]
        );
        let w2 = Want { local_root: "/OtherTop/coffee/proj", ..w };
        assert!(plan(&w2).is_err());
    }
}
