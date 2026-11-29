#![cfg_attr(not(windows), allow(dead_code))]
//! Windows 后端用到的纯函数（路径、通配符、时间转换）。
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
}
