//! Native Windows Open/Save dialogs, configured so that Windows does NOT add the
//! chosen file to "Recent items" (FOS_DONTADDTORECENT) and the working directory
//! is not changed.

use std::path::{Path, PathBuf};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FileOpenDialog, FileSaveDialog, IFileDialog, IFileOpenDialog, IFileSaveDialog, IShellItem, SHCreateItemFromParsingName,
    FOS_DONTADDTORECENT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST,
    SIGDN_FILESYSPATH,
};

pub struct Filter {
    pub name: String,
    /// extensions without dot, e.g. ["mp4", "mkv"]; ["*"] = all files
    pub exts: Vec<String>,
}

pub fn open_file(title: &str, filters: &[Filter]) -> Option<PathBuf> {
    show(true, title, filters, None, None, None)
}

pub fn save_file(title: &str, filters: &[Filter], dir: Option<&Path>, name: &str, default_ext: &str) -> Option<PathBuf> {
    show(false, title, filters, dir, Some(name), Some(default_ext))
}

fn show(open: bool, title: &str, filters: &[Filter], dir: Option<&Path>, name: Option<&str>, ext: Option<&str>) -> Option<PathBuf> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let dlg: IFileDialog = if open {
            let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            windows::core::Interface::cast(&d).ok()?
        } else {
            let d: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            windows::core::Interface::cast(&d).ok()?
        };
        let mut opts = dlg.GetOptions().ok()? | FOS_DONTADDTORECENT | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR;
        opts |= if open { FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST } else { FOS_OVERWRITEPROMPT };
        dlg.SetOptions(opts).ok()?;
        let _ = dlg.SetTitle(&HSTRING::from(title));

        // keep the wide strings alive while the dialog uses them
        let strings: Vec<(HSTRING, HSTRING)> = filters
            .iter()
            .map(|f| {
                let spec = f.exts.iter().map(|e| if e == "*" { "*.*".to_string() } else { format!("*.{e}") }).collect::<Vec<_>>().join(";");
                (HSTRING::from(f.name.as_str()), HSTRING::from(spec))
            })
            .collect();
        let specs: Vec<COMDLG_FILTERSPEC> = strings
            .iter()
            .map(|(n, s)| COMDLG_FILTERSPEC { pszName: PCWSTR(n.as_ptr()), pszSpec: PCWSTR(s.as_ptr()) })
            .collect();
        if !specs.is_empty() {
            let _ = dlg.SetFileTypes(&specs);
        }
        if let Some(d) = dir {
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(d.as_os_str()), None) {
                let _ = dlg.SetFolder(&item);
            }
        }
        if let Some(n) = name {
            let _ = dlg.SetFileName(&HSTRING::from(n));
        }
        if let Some(e) = ext {
            let _ = dlg.SetDefaultExtension(&HSTRING::from(e));
        }
        let owner = GetActiveWindow();
        dlg.Show(if owner.is_invalid() { None } else { Some(owner) }).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(PathBuf::from)
    }
}
