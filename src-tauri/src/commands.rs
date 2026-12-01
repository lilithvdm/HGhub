use serde_json::{json, Value};
use tauri::{Emitter, Manager};
use tauri_plugin_dialog::DialogExt;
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

/// 把当前这一集下载成 MPEG-TS：只接受本机媒体代理地址，保存位置由用户当场挑选。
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
    // 播放页可能开着「窗口置顶」，系统保存对话框会被压在它后面，看起来像没反应。
    let window = app.get_webview_window("main");
    let pinned = window
        .as_ref()
        .and_then(|window| window.is_always_on_top().ok())
        .unwrap_or(false);
    if pinned {
        if let Some(window) = &window {
            let _ = window.set_always_on_top(false);
        }
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut dialog = app
        .dialog()
        .file()
        .set_file_name(name.as_str())
        .add_filter("MPEG-TS 视频", &["ts"]);
    if let Some(window) = &window {
        // 不给对话框指定父窗口时它是个无主窗口：会被播放器压在后面，甚至缩进任务栏，
        // 用户只看到「正在准备下载」却找不到要填写保存位置的那个窗口。
        let _ = window.set_focus();
        dialog = dialog.set_parent(window);
    }
    dialog.save_file(move |picked| {
        let _ = tx.send(picked);
    });
    let picked = rx.await.map_err(|_| "保存对话框已关闭".to_string())?;
    if pinned {
        if let Some(window) = &window {
            let _ = window.set_always_on_top(true);
        }
    }
    let Some(picked) = picked else {
        return Err("已取消下载".into());
    };
    let path = std::path::PathBuf::from(picked.to_string());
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
        Err(error) => {
            let _ = std::fs::remove_file(&path);
            Err(error.message)
        }
    }
}
