use serde_json::{json, Value};
use tauri::{Emitter, Manager};
use tauri_plugin_opener::OpenerExt;

#[cfg(target_os = "android")]
pub struct OrientationPlugin(pub tauri::plugin::PluginHandle<tauri::Wry>);

#[cfg(target_os = "android")]
#[tauri::command]
pub async fn set_orientation(landscape: bool, plugin: tauri::State<'_, OrientationPlugin>) -> Result<(), String> {
    plugin.0.run_mobile_plugin_async::<()>("setOrientation", serde_json::json!({"landscape": landscape})).await
        .map_err(|error| error.to_string())
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub fn set_orientation(landscape: bool) -> Result<(), String> {
    let _ = landscape;
    Err("当前平台不支持原生屏幕方向切换".into())
}

#[tauri::command]
pub fn app_boot() -> Value {
    json!({"strict_security":crate::network_policy::strict_security()})
}
#[tauri::command]
pub fn security_set(strict: bool) -> Result<bool, String> {
    crate::network_policy::set_strict_security(strict)?;
    Ok(crate::network_policy::strict_security())
}
#[tauri::command]
pub fn debug_log(app: tauri::AppHandle, msg: String) -> Result<(), String> {
    crate::logging::append_debug(&app.path().app_data_dir().map_err(|e| e.to_string())?, &msg)
}
#[tauri::command]
pub fn open_url(app: tauri::AppHandle, url: String) -> Result<(), String> {
    let target = crate::network_policy::parse_target(&url)?;
    app.opener()
        .open_url(target.as_str(), None::<&str>)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn open_external_media(app: tauri::AppHandle, url: String) -> Result<(), String> {
    hghub_hpp::model::url(&url, true, true).map_err(|e| e.message)?;
    app.opener().open_url(url, None::<&str>).map_err(|e| e.to_string())
}

/// 把当前这一集下载成 MPEG-TS：只接受本机媒体代理地址。
///
/// 不再弹系统保存对话框：那个对话框在播放器上时有时无（无主窗口会被压在后面，
/// 指定父窗口后又会被系统立刻关掉），用户只会看到「正在准备下载」永远不动。
/// 现在直接存到「视频\HGhub」下，界面上显示完整路径并能一键打开所在文件夹，
/// 想换位置下载完自己挪走即可——路径是可见的，不是隐形的。
#[tauri::command]
pub async fn download_episode(
    app: tauri::AppHandle,
    url: String,
    name: String,
) -> Result<Value, String> {
    // 这个命令只能下载本机媒体代理里的会话，不该变成任意网址下载器。
    if !(url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:")) {
        return Err("下载地址无效".into());
    }
    let path = download_path(&app, &name)?;
    let events = app.clone();
    let result = hghub_hpp::media::download::episode(&url, &path, &move |progress| {
        let _ = events.emit(
            "hgdl-progress",
            json!({"done": progress.done, "total": progress.total, "bytes": progress.bytes}),
        );
    })
    .await;
    match result {
        Ok(bytes) => Ok(json!({"path": path.to_string_lossy(), "bytes": bytes})),
        // 失败不再删半成品：`.part` + `.part.json` 留在落点，再点一次「下载本集」会从断点续传。
        Err(error) => Err(format!("{}（已保留进度，再点一次可续传）", error.message)),
    }
}

/// 下载落点：`F:\GAME&PIC\VIDEO\HGHUB\<名字>.ts`（这机器上片库的习惯目录）；
/// 换台机器或没挂 F 盘时退回系统「视频」目录下的 HGhub。重名时加序号，不覆盖已有文件。
const PREFERRED_ROOT: &str = r"F:\GAME&PIC\VIDEO\HGHUB";

fn download_path(app: &tauri::AppHandle, name: &str) -> Result<std::path::PathBuf, String> {
    let preferred = std::path::PathBuf::from(PREFERRED_ROOT);
    let base = if std::fs::create_dir_all(&preferred).is_ok() && preferred.is_dir() {
        preferred
    } else {
        app.path()
            .video_dir()
            .or_else(|_| app.path().home_dir())
            .map_err(|e| e.to_string())?
            .join("HGhub")
    };
    std::fs::create_dir_all(&base).map_err(|e| format!("无法创建下载目录：{e}"))?;
    let safe: String = name
        .chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) { ' ' } else { c })
        .collect();
    let stem = std::path::Path::new(safe.trim())
        .file_stem()
        .map(|s| s.to_string_lossy().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "视频".into());
    // 半成品叫 `<名字>.ts.part`，完成时才改成 `.ts`；所以只要没有完成的同名文件，
    // 这里就会给出同一个名字，再点一次「下载本集」自然续传。
    let mut target = base.join(format!("{stem}.ts"));
    let mut n = 2;
    while target.exists() {
        target = base.join(format!("{stem} ({n}).ts"));
        n += 1;
    }
    Ok(target)
}

/// 在资源管理器里定位下载好的文件。
#[tauri::command]
pub fn reveal_download(app: tauri::AppHandle, path: String) -> Result<(), String> {
    let target = std::path::PathBuf::from(&path);
    if !target.exists() {
        return Err("文件不存在或已被移动".into());
    }
    app.opener()
        .reveal_item_in_dir(&target)
        .map_err(|e| e.to_string())
}
