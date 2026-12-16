use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use tauri::Manager;

#[tauri::command]
pub fn extension_folder() -> Result<PathBuf, String> {
    let folder = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name("browser-extension");
    if !folder.join("manifest.json").is_file() {
        return Err("Missing browser extension".into());
    }
    Ok(folder)
}

#[tauri::command]
pub fn open_extensions(browser: &str) -> Result<(), String> {
    // Never accept an executable or a URL from the webview.
    let (relative, page) = match browser {
        "chrome" => (
            r"Google\Chrome\Application\chrome.exe",
            "chrome://extensions/",
        ),
        "edge" => (
            r"Microsoft\Edge\Application\msedge.exe",
            "edge://extensions/",
        ),
        "brave" => (
            r"BraveSoftware\Brave-Browser\Application\brave.exe",
            "brave://extensions/",
        ),
        "vivaldi" => (r"Vivaldi\Application\vivaldi.exe", "vivaldi://extensions/"),
        "opera" => (r"Programs\Opera\opera.exe", "opera://extensions/"),
        "chromium" => (r"Chromium\Application\chrome.exe", "chrome://extensions/"),
        _ => return Err("Unknown browser".into()),
    };
    let exe = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|base| PathBuf::from(base).join(relative))
        .find(|p| p.is_absolute() && p.is_file())
        .ok_or("Unknown browser location")?;
    std::process::Command::new(exe)
        .arg(page)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn export_feedback(app: tauri::AppHandle, report: String) -> Result<PathBuf, String> {
    if report.len() > 16384
        || !serde_json::from_str::<serde_json::Value>(&report).is_ok_and(|v| v["schema"] == 1)
    {
        return Err("Invalid report".into());
    }
    let folder = app.path().download_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let path = folder.join(format!("HaDM-{}.json", uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| e.to_string())?;
    if let Err(error) = file
        .write_all(report.as_bytes())
        .and_then(|_| file.sync_all())
    {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(error.to_string());
    }
    Ok(path)
}
