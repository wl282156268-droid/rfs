//! Windows：账号 → SID、SDDL → 安全描述符。多用户时每个名字的目录只给它的主人访问，靠的就是这里生成的安全描述符。
//!
//! 只用 advapi32 / kernel32 里几十年没变过的几个函数，手写声明，不引入 `windows` crate。
//! 纯文本的部分（SDDL 拼接、SID 格式检查）在 winutil.rs，那里有在任何系统上都能跑的测试。

use crate::hub::Owner;
use crate::winutil::is_sid;
use anyhow::{anyhow, Result};
use std::ffi::c_void;
use std::sync::Mutex;

type Bool = i32;
type Handle = *mut c_void;

#[link(name = "advapi32")]
extern "system" {
    fn LookupAccountNameW(
        system: *const u16,
        account: *const u16,
        sid: *mut c_void,
        sid_len: *mut u32,
        domain: *mut u16,
        domain_len: *mut u32,
        sid_use: *mut i32,
    ) -> Bool;
    fn ConvertSidToStringSidW(sid: *mut c_void, out: *mut *mut u16) -> Bool;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl: *const u16,
        revision: u32,
        out: *mut *mut c_void,
        out_len: *mut u32,
    ) -> Bool;
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> Bool;
    fn GetTokenInformation(token: Handle, class: u32, info: *mut c_void, len: u32, ret_len: *mut u32) -> Bool;
}

#[link(name = "kernel32")]
extern "system" {
    fn LocalFree(mem: *mut c_void) -> *mut c_void;
    fn GetCurrentProcess() -> Handle;
    fn CloseHandle(h: Handle) -> Bool;
    fn GetLastError() -> u32;
}

const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_USER_CLASS: u32 = 1;
const SDDL_REVISION_1: u32 = 1;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 把系统分配的 SID 转成 `S-1-…` 文本。
unsafe fn sid_text(sid: *mut c_void) -> Result<String> {
    let mut p: *mut u16 = std::ptr::null_mut();
    if ConvertSidToStringSidW(sid, &mut p) == 0 || p.is_null() {
        return Err(anyhow!("ConvertSidToStringSidW 失败（错误 {}）", GetLastError()));
    }
    let mut n = 0usize;
    while *p.add(n) != 0 {
        n += 1;
    }
    let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
    LocalFree(p.cast());
    Ok(s)
}

/// 账号名（`alice`、`DOMAIN\alice`、`alice@corp.example`）→ SID 文本。
pub fn account_sid(name: &str) -> Result<String> {
    let w = wide(name);
    let mut sid = vec![0u8; 256];
    let mut domain = vec![0u16; 256];
    let (mut sid_len, mut dom_len, mut sid_use) = (sid.len() as u32, domain.len() as u32, 0i32);
    let ok = unsafe {
        LookupAccountNameW(
            std::ptr::null(),
            w.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut sid_len,
            domain.as_mut_ptr(),
            &mut dom_len,
            &mut sid_use,
        )
    };
    if ok == 0 {
        return Err(anyhow!("这台电脑上找不到账号 {name:?}（错误 {}）", unsafe { GetLastError() }));
    }
    unsafe { sid_text(sid.as_mut_ptr().cast()) }
}

/// 运行 rfs-mounter.exe 的账号的 SID。
pub fn process_sid() -> Result<String> {
    unsafe {
        let mut tok: Handle = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return Err(anyhow!("OpenProcessToken 失败（错误 {}）", GetLastError()));
        }
        // TOKEN_USER 开头是指向 SID 的指针，SID 本身跟在后面；用 u64 数组保证对齐
        let mut buf = vec![0u64; 64];
        let mut ret = 0u32;
        let ok = GetTokenInformation(tok, TOKEN_USER_CLASS, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut ret);
        let err = GetLastError();
        CloseHandle(tok);
        if ok == 0 {
            return Err(anyhow!("GetTokenInformation 失败（错误 {err}）"));
        }
        let sid = *(buf.as_ptr() as *const *mut c_void);
        sid_text(sid)
    }
}

/// SDDL 文本 → 自相对格式的安全描述符（WinFsp 要的就是这种格式的字节）。
pub fn sd_from_sddl(sddl: &str) -> Result<Vec<u8>> {
    let w = wide(sddl);
    let mut p: *mut c_void = std::ptr::null_mut();
    let mut len = 0u32;
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(w.as_ptr(), SDDL_REVISION_1, &mut p, &mut len) == 0
            || p.is_null()
        {
            return Err(anyhow!("安全描述符 {sddl:?} 不合法（错误 {}）", GetLastError()));
        }
        let v = std::slice::from_raw_parts(p as *const u8, len as usize).to_vec();
        LocalFree(p);
        Ok(v)
    }
}

// ---- Owner 里放不下字符串（它是 Copy 的，Linux 上就是 uid/gid），所以 Windows 把 SID 存在这张表里，
// Owner.uid 是表里的序号 + 1；0 表示“不限制访问”。不同的账号数量很少，表不会变大。
static SIDS: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn owner_for_sid(sid: &str) -> Owner {
    let mut t = SIDS.lock().unwrap();
    let i = match t.iter().position(|s| s == sid) {
        Some(i) => i,
        None => {
            t.push(sid.to_string());
            t.len() - 1
        }
    };
    Owner { uid: i as u32 + 1, gid: 0 }
}

/// 不限制访问的“主人”：和以前的 Windows 版一样，谁都能访问。
pub const ANYONE: Owner = Owner { uid: 0, gid: 0 };

pub fn owner_sid(o: Owner) -> Option<String> {
    let i = (o.uid as usize).checked_sub(1)?;
    SIDS.lock().unwrap().get(i).cloned()
}

/// 账号名或 SID 文本 → Owner。
pub fn resolve(spec: &str) -> Result<Owner> {
    let sid = if is_sid(spec) { spec.to_string() } else { account_sid(spec)? };
    Ok(owner_for_sid(&sid))
}

/// 显示用：`S-1-5-…`，或者“所有人”。
pub fn describe(o: Owner) -> String {
    owner_sid(o).unwrap_or_else(|| "所有人（不限制）".to_string())
}
