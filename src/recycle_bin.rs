use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;

use anyhow::{Result, anyhow};
use windows::Win32::Foundation::ERROR_CANCELLED;
use windows::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING,
    SHFILEOPSTRUCTW, SHFileOperationW,
};
use windows::core::PCWSTR;

#[derive(Debug, PartialEq, Eq)]
pub enum Deletion {
    Done,
    Declined,
}

pub fn move_to_recycle_bin(path: &Path) -> Result<Deletion> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.extend([0, 0]);
    let mut operation = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(wide.as_ptr()),
        fFlags: (FOF_ALLOWUNDO
            | FOF_NOCONFIRMATION
            | FOF_NOERRORUI
            | FOF_SILENT
            | FOF_WANTNUKEWARNING)
            .0 as u16,
        ..Default::default()
    };
    let code = unsafe { SHFileOperationW(&mut operation) };
    if code == ERROR_CANCELLED.0 as i32 || (code == 0 && operation.fAnyOperationsAborted.as_bool())
    {
        return Ok(Deletion::Declined);
    }
    if code != 0 {
        return Err(anyhow!(
            "failed to move {} to the recycle bin (code {code})",
            path.display()
        ));
    }
    Ok(Deletion::Done)
}

#[cfg(test)]
mod tests {
    use std::os::windows::fs::OpenOptionsExt as _;

    use super::*;

    #[test]
    fn file_leaves_its_folder() {
        let path = std::env::temp_dir().join(format!("replay-recycle-{}.txt", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        assert_eq!(move_to_recycle_bin(&path).unwrap(), Deletion::Done);
        assert!(!path.exists());
    }

    #[test]
    fn a_file_in_use_is_an_error_worth_retrying() {
        let path = std::env::temp_dir().join(format!("replay-locked-{}.txt", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let outcome = move_to_recycle_bin(&path);
        drop(locked);
        std::fs::remove_file(&path).ok();
        assert!(outcome.is_err());
    }
}
