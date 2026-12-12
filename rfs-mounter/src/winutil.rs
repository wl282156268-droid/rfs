#![cfg_attr(not(windows), allow(dead_code))]
//! Windows 后端用到的纯函数（路径、通配符、时间转换、多用户路由、安全描述符的 SDDL 文本）。
//! 与平台无关，所以在任何系统上都会编译、都能跑测试；只有 Windows 后端会真正调用它们。

/// WinFsp 给的文件名形如 `\dir\file`，转成协议里用的 `/dir/file`；根目录是 `/`。
pub fn to_rfs_path(s: &str) -> String {
    let s = s.replace('\\', "/");
    let t = s.trim_matches('/');
    if t.is_empty() {
        "/".to_string()
    } else {
        format!("/{t}")
    }
}

/// 拆成 (父目录, 名字)。
pub fn split_path(path: &str) -> (String, String) {
    match path.rfind('/') {
        Some(0) | None => ("/".to_string(), path.trim_start_matches('/').to_string()),
        Some(i) => (path[..i].to_string(), path[i + 1..].to_string()),
    }
}

/// Windows 目录枚举的通配符：`*` 匹配任意串，`?` 匹配单个字符，不区分大小写。
pub fn wild_match(pat: &str, name: &str) -> bool {
    if pat == "*" || pat == "*.*" {
        return true;
    }
    let p: Vec<char> = pat.chars().flat_map(|c| c.to_lowercase()).collect();
    let n: Vec<char> = name.chars().flat_map(|c| c.to_lowercase()).collect();
    let (mut pi, mut ni) = (0usize, 0usize);
    let (mut star, mut mark): (Option<usize>, usize) = (None, 0);
    while ni < n.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Unix 纳秒 → Windows FILETIME（1601-01-01 起，100 纳秒为单位）。
pub fn filetime_from_ns(ns: i64) -> u64 {
    (ns.max(0) as u64) / 100 + 116_444_736_000_000_000
}

/// Windows FILETIME → Unix 纳秒。WinFsp 用 0（以及全 1）表示“这个时间不要改”，返回 `None`；
/// 早于 1970 年的时间也当作“不改”（协议用 Unix 纳秒，这里不去处理更早的时间）。
pub fn unix_ns_from_filetime(ft: u64) -> Option<i64> {
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    if ft == 0 || ft == u64::MAX || ft < EPOCH_DIFF {
        return None;
    }
    Some(((ft - EPOCH_DIFF) as i64).saturating_mul(100))
}

/// 分配大小：按 4KB 向上取整。
pub fn alloc_size(size: u64) -> u64 {
    (size + 4095) & !4095
}


/// 多用户路由：卷上的第一级目录就是名字。`/alice/src/a.rs` → `("alice", "/src/a.rs")`，
/// `/alice` → `("alice", "/")`；卷根目录 `/` 返回 `None`。参数是 `to_rfs_path` 的结果。
pub fn split_route(path: &str) -> Option<(&str, String)> {
    let t = path.trim_start_matches('/');
    if t.is_empty() {
        return None;
    }
    match t.find('/') {
        None => Some((t, "/".to_string())),
        Some(i) => Some((&t[..i], t[i..].to_string())),
    }
}

/// 不同名字的文件编号不能撞：高 16 位放名字的序号（从 1 开始），低 48 位放 Core 里的编号。
/// 卷根目录固定是 1（名字的编号至少是 1<<48，不会和它撞）。
pub const ROOT_INDEX: u64 = 1;
pub fn slot_index(slot_id: u64, ino: u64) -> u64 {
    (slot_id << 48) | (ino & 0xFFFF_FFFF_FFFF)
}

/// 形如 `S-1-5-21-…` 的 SID 文本（只检查格式，不查是否存在）。
pub fn is_sid(s: &str) -> bool {
    let mut it = s.split('-');
    if it.next() != Some("S") || it.next() != Some("1") {
        return false;
    }
    let rest: Vec<&str> = it.collect();
    !rest.is_empty()
        && rest.len() <= 16
        && rest.iter().all(|p| !p.is_empty() && p.len() <= 10 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// 系统服务账号（LocalSystem / LocalService / NetworkService）。以它们运行时，默认主人没有意义（普通用户会被挡在外面），
/// 所以这种情况下不加访问限制，和以前一样谁都能访问。
pub fn is_service_sid(s: &str) -> bool {
    matches!(s, "S-1-5-18" | "S-1-5-19" | "S-1-5-20")
}

/// 某个名字下所有文件和目录的安全描述符：只有主人、SYSTEM 和（以管理员身份运行的）Administrators 能访问。
/// 对应 Linux 上挂载目录的 0700 + 归主人所有。
pub fn owner_sddl(sid: &str) -> String {
    format!("O:{sid}G:{sid}D:P(A;;FA;;;{sid})(A;;FA;;;SY)(A;;FA;;;BA)")
}

/// 卷根目录：所有人都能列出有哪些名字、进入自己的目录（进不进得去由各名字自己的安全描述符决定），
/// 但不能在根目录里新建、删除、改名。
pub const ROOT_SDDL: &str = "O:BAG:BAD:P(A;;FRFX;;;WD)(A;;FA;;;SY)(A;;FA;;;BA)";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(to_rfs_path("\\"), "/");
        assert_eq!(to_rfs_path("\\a\\b.txt"), "/a/b.txt");
        assert_eq!(to_rfs_path("\\a\\b\\"), "/a/b");
        assert_eq!(split_path("/a/b.txt"), ("/a".to_string(), "b.txt".to_string()));
        assert_eq!(split_path("/a"), ("/".to_string(), "a".to_string()));
    }

    #[test]
    fn wildcards() {
        assert!(wild_match("*", "anything"));
        assert!(wild_match("*.*", "noext"));
        assert!(wild_match("*.TXT", "readme.txt"));
        assert!(wild_match("a?c", "abc"));
        assert!(wild_match("a*c*e", "abcde"));
        assert!(!wild_match("a?c", "ac"));
        assert!(!wild_match("*.rs", "main.c"));
        assert!(wild_match("README.md", "readme.MD"));
    }

    #[test]
    fn times_and_sizes() {
        assert_eq!(filetime_from_ns(0), 116_444_736_000_000_000);
        assert_eq!(filetime_from_ns(1_000_000_000), 116_444_736_000_000_000 + 10_000_000);
        assert_eq!(unix_ns_from_filetime(0), None);
        assert_eq!(unix_ns_from_filetime(u64::MAX), None);
        assert_eq!(unix_ns_from_filetime(1), None);
        assert_eq!(unix_ns_from_filetime(116_444_736_000_000_000), Some(0));
        assert_eq!(
            unix_ns_from_filetime(116_444_736_000_000_000 + 10_000_000),
            Some(1_000_000_000)
        );
        assert_eq!(alloc_size(0), 0);
        assert_eq!(alloc_size(1), 4096);
        assert_eq!(alloc_size(4096), 4096);
        assert_eq!(alloc_size(4097), 8192);
    }

    #[test]
    fn routes() {
        assert_eq!(split_route("/"), None);
        assert_eq!(split_route("/alice"), Some(("alice", "/".to_string())));
        assert_eq!(split_route("/alice/src/a.rs"), Some(("alice", "/src/a.rs".to_string())));
        assert_eq!(split_route(&to_rfs_path("\\bob\\x\\")), Some(("bob", "/x".to_string())));
        assert_eq!(slot_index(1, 5), (1 << 48) | 5);
        assert_ne!(slot_index(1, 1), ROOT_INDEX);
        assert_ne!(slot_index(1, 7), slot_index(2, 7));
    }

    #[test]
    fn sids() {
        assert!(is_sid("S-1-5-18"));
        assert!(is_sid("S-1-5-21-3623811015-3361044348-30300820-1013"));
        assert!(!is_sid("S-1-"));
        assert!(!is_sid("S-1-5-x"));
        assert!(!is_sid("alice"));
        assert!(!is_sid("S-1-5-21)(A;;FA;;;WD"));
        assert!(is_service_sid("S-1-5-18"));
        assert!(!is_service_sid("S-1-5-21-1-2-3-1000"));
        let s = owner_sddl("S-1-5-21-1-2-3-1000");
        assert!(s.starts_with("O:S-1-5-21-1-2-3-1000G:S-1-5-21-1-2-3-1000D:P"));
        assert!(s.contains("(A;;FA;;;S-1-5-21-1-2-3-1000)"));
        assert!(!s.contains(";WD)"));
    }
}
