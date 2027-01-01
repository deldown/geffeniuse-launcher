use crate::*;

#[tauri::command]
pub(crate) async fn get_settings(app: State<'_, App>) -> R<Settings> {
    Ok(app.settings.lock().await.clone())
}

#[tauri::command]
pub(crate) async fn save_settings(app: State<'_, App>, settings: Settings) -> R<Settings> {
    let s = settings.clone().sanitized();
    if settings.discord_presence && !core::settings::valid_discord_application_id(settings.discord_application_id.trim()) {
        return Err("Discord Application ID must contain 17–20 digits".into());
    }
    let mut stored = app.settings.lock().await;
    s.save(&app.dirs).await.map_err(err)?;
    *stored = s.clone();
    drop(stored);
    if !s.curseforge_usable() {
        app.details_cache.lock().unwrap().retain(|(src, _), _| src != "curseforge");
        app.pack_contents_cache.lock().unwrap().retain(|(src, _), _| src != "curseforge");
    }
    app.discord.configure(&s);
    Ok(s)
}

#[derive(serde::Serialize)]
pub(crate) struct UsageConsent {
    available: bool,
    /// There may be an answer, but it cannot be read right now: do not ask, but still offer the switch.
    unreadable: bool,
    #[serde(flatten)]
    consent: core::usage::Consent,
}

#[tauri::command]
pub(crate) async fn usage_consent(app: State<'_, App>) -> R<UsageConsent> {
    let read = core::usage::consent(&app.dirs).await;
    Ok(UsageConsent { available: core::usage::available(), unreadable: read.is_err(), consent: read.unwrap_or_default() })
}

#[tauri::command]
pub(crate) async fn set_usage_consent(app: State<'_, App>, yes: bool, seen: String) -> R<UsageConsent> {
    Ok(UsageConsent { available: core::usage::available(), unreadable: false, consent: core::usage::set_consent(&app.dirs, yes, &seen).await.map_err(err)? })
}

#[tauri::command]
pub(crate) async fn count_start(app: State<'_, App>) -> R<()> {
    if core::usage::available() && !cfg!(debug_assertions) {
        core::usage::count_start(&app.dirs, &app.counted, core::usage::send(app.http.clone())).await.map_err(err)?;
    }
    Ok(())
}
