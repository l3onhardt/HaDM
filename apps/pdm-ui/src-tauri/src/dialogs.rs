use tauri::{AppHandle, Manager};
use windows::{
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND},
        System::Com::*,
        UI::Shell::{Common::COMDLG_FILTERSPEC, *},
    },
    core::{HRESULT, HSTRING, w},
};
struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}
fn choose(
    owner: isize,
    initial: Option<String>,
    tool: Option<String>,
) -> windows::core::Result<Option<String>> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok()?;
        let _apartment = Apartment;
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let mut flags =
            dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR;
        if let Some(tool) = tool {
            flags |= FOS_FILEMUSTEXIST;
            dialog.SetTitle(&HSTRING::from(format!("选择 {tool} 可执行文件")))?;
            dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
                pszName: w!("可执行文件 (*.exe)"),
                pszSpec: w!("*.exe"),
            }])?;
        } else {
            flags |= FOS_PICKFOLDERS;
            dialog.SetTitle(w!("选择下载目录"))?;
            if let Some(dir) = initial.filter(|v| std::path::Path::new(v).is_dir()) {
                let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(dir), None)?;
                dialog.SetFolder(&item)?;
            }
        }
        dialog.SetOptions(flags)?;
        if let Err(e) = dialog.Show(Some(HWND(owner as *mut _))) {
            if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(e);
        }
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let value = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        Ok(Some(value?))
    }
}
async fn pick(
    app: AppHandle,
    initial: Option<String>,
    tool: Option<String>,
) -> Result<Option<String>, String> {
    let window = app
        .get_webview_window("main")
        .ok_or("Main window unavailable")?;
    let owner = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("pdm-dialog-sta".into())
        .spawn(move || {
            let _ = tx.send(choose(owner, initial, tool).map_err(|e| e.to_string()));
        })
        .map_err(|e| e.to_string())?;
    rx.await.map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn pick_directory(
    app: AppHandle,
    initial_dir: Option<String>,
) -> Result<Option<String>, String> {
    pick(app, initial_dir, None).await
}
#[tauri::command]
pub async fn pick_executable(app: AppHandle, tool: String) -> Result<Option<String>, String> {
    if !matches!(
        tool.as_str(),
        "yt-dlp" | "yt_dlp" | "ffmpeg" | "ffprobe" | "node" | "deno"
    ) {
        return Err("Unknown tool".into());
    }
    pick(app, None, Some(tool)).await
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn creates_native_dialog_on_sta() {
        std::thread::spawn(|| unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            let _sta = Apartment;
            let dlg: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).unwrap();
            dlg.SetOptions(dlg.GetOptions().unwrap() | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
                .unwrap();
            assert!(dlg.GetOptions().unwrap().contains(FOS_PICKFOLDERS));
        })
        .join()
        .unwrap();
    }
}
