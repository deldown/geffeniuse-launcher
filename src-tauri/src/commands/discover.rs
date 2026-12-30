use crate::*;

#[derive(Serialize)]
pub(crate) struct PackHit {
    pub(crate) source: &'static str,
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) icon: Option<String>,
    pub(crate) downloads: u64,
    pub(crate) author: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) preview: Option<String>,
}

#[tauri::command]
pub(crate) async fn search_modpacks(app: State<'_, App>, source: String, query: String, offset: u32) -> R<Vec<PackHit>> {
    let query: String = query.chars().filter(|c| !c.is_control()).take(100).collect();
    match source.as_str() {
        "modrinth" => {
            let r = core::modrinth::search_modpacks(&app.http, &query, offset, 20).await.map_err(err)?;
            Ok(r.hits
                .into_iter()
                .map(|h| {
                    let preview = h.preview_url();
                    PackHit {
                        source: "modrinth",
                        id: h.project_id,
                        title: h.title,
                        description: h.description,
                        icon: h.icon_url,
                        downloads: h.downloads,
                        author: h.author,
                        preview,
                    }
                })
                .collect())
        }
        "curseforge" => {
            let cf = cf_client(&*app.settings.lock().await)?;
            let r = cf.search_modpacks(&app.http, &query, offset, 20).await.map_err(err)?;
            Ok(r.into_iter()
                .map(|m| {
                    let preview = m.preview_url();
                    PackHit {
                        source: "curseforge",
                        id: m.id.to_string(),
                        title: m.name,
                        description: m.summary,
                        icon: m.logo.map(|l| l.thumbnail_url),
                        downloads: m.download_count as u64,
                        author: String::new(),
                        preview,
                    }
                })
                .collect())
        }
        _ => Err("unknown source".into()),
    }
}

#[derive(Serialize)]
pub(crate) struct PackVersion {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) game_versions: Vec<String>,
    pub(crate) loaders: Vec<String>,
}

#[tauri::command]
pub(crate) async fn modrinth_pack_versions(app: State<'_, App>, project: String) -> R<Vec<PackVersion>> {
    let v = core::modrinth::versions(&app.http, &project).await.map_err(err)?;
    Ok(v.into_iter()
        .map(|v| PackVersion { id: v.id, name: v.version_number, game_versions: v.game_versions, loaders: v.loaders })
        .collect())
}

/// Best effort: gives a freshly installed pack the project's own icon.
pub(crate) async fn apply_pack_icon(app: &App, id: &str, url: Option<String>) {
    let Some(url) = url.filter(|u| core::details::image_host_ok(u)) else { return };
    let Ok(resp) = app.http.get(&url).send().await else { return };
    if let Ok(bytes) = resp.bytes().await {
        let _ = core::instance::set_icon_bytes(&app.dirs, id, &bytes).await;
    }
}

pub(crate) fn cf_client(s: &Settings) -> Result<CurseForge, String> {
    if !s.curseforge_usable() {
        return Err("CurseForge is switched off (Options)".into());
    }
    Ok(CurseForge::new(s.curseforge_key.clone()))
}

#[tauri::command]
pub(crate) async fn curseforge_pack_versions(app: State<'_, App>, project: String) -> R<Vec<PackVersion>> {
    let id: u32 = project.parse().map_err(err)?;
    let cf = cf_client(&*app.settings.lock().await)?;
    let files = cf.mod_files(&app.http, id).await.map_err(err)?;
    Ok(files
        .into_iter()
        .map(|f| {
            let (loaders, versions): (Vec<String>, Vec<String>) = f.game_versions.into_iter().partition(|g| g.chars().next().is_some_and(|c| !c.is_ascii_digit()));
            PackVersion { id: f.id.to_string(), name: f.file_name, game_versions: versions, loaders }
        })
        .collect())
}

#[tauri::command]
pub(crate) async fn install_curseforge_pack(app: State<'_, App>, handle: AppHandle, project: String, version: String, icon: Option<String>) -> R<ImportResult> {
    cancellable(&app, |cancel| install_curseforge_pack_inner(&app, handle, project, version, icon, cancel)).await
}

pub(crate) async fn install_curseforge_pack_inner(
    app: &App,
    handle: AppHandle,
    project: String,
    version: String,
    icon: Option<String>,
    cancel: core::packs::Cancel,
) -> R<ImportResult> {
    emit_progress(&handle, "prepare", Progress { done: 0, total: 0 });
    let (pid, fid): (u32, u32) = (project.parse().map_err(err)?, version.parse().map_err(err)?);
    let settings = app.settings.lock().await.clone();
    let cf = cf_client(&settings)?;
    let files = cancel.run(cf.mod_files(&app.http, pid)).await.map_err(err)?;
    let f = files.into_iter().find(|f| f.id == fid).ok_or("version not found")?;
    let url = f.download_url.clone().ok_or("The author does not allow downloads outside curseforge.com")?;
    if !core::download::pack_host_allowed(&url) || !f.file_name.ends_with(".zip") {
        return Err("unexpected pack file".into());
    }
    let dest = app.dirs.cache().join(format!("cf-{fid}.zip"));
    let job = core::download::Job { url, dest: dest.clone(), sha1: f.sha1(), size: Some(f.file_length) };
    let dl = cancel.run(core::download::download_one(&app.http, &job)).await;
    if let Err(e) = dl {
        let _ = tokio::fs::remove_file(&dest).await;
        return Err(err(e));
    }
    let h = handle.clone();
    let r = core::packs::import_curseforge_zip(&app.dirs, &app.http, &cf, &dest, settings.parallel_downloads as usize, cancel.clone(), move |stage, p| emit_progress(&h, stage, p)).await;
    let _ = tokio::fs::remove_file(&dest).await;
    let r = r.map_err(err)?;
    let mut inst = r.instance;
    let finish: R<ImportResult> = async {
        inst.source = Some(format!("curseforge:{pid}"));
        core::instance::save(&app.dirs, &inst).await.map_err(err)?;
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        emit_progress(&handle, "identify", Progress { done: 0, total: 0 });
        let (_, id_res) = tokio::join!(
            cancel.run(async { apply_pack_icon(app, &inst.id, icon).await; Ok(()) }),
            cancel.run(core::mods::identify(&app.dirs, &app.http, &inst.id))
        );
        if id_res.is_err() && cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let instance = core::instance::get(&app.dirs, &inst.id).await.map_err(err)?;
        Ok(ImportResult { instance, manual: r.manual })
    }
    .await;
    if finish.is_err() && cancel.is_cancelled() {
        let _ = core::instance::delete(&app.dirs, &inst.id).await;
    }
    finish
}

#[tauri::command]
pub(crate) async fn modpack_contents(app: State<'_, App>, source: String, project: String) -> R<Vec<core::packs::PackEntry>> {
    let cf = if source == "curseforge" {
        Some(cf_client(&*app.settings.lock().await)?)
    } else {
        None
    };
    let cache_key = (source.clone(), project.clone());
    {
        let cache = app.pack_contents_cache.lock().unwrap();
        if let Some((at, list)) = cache.get(&cache_key) {
            if at.elapsed() < std::time::Duration::from_secs(10 * 60) {
                return Ok(list.clone());
            }
        }
    }
    let list = match source.as_str() {
        "modrinth" => core::packs::contents_modrinth(&app.dirs, &app.http, &project).await.map_err(err)?,
        "curseforge" => {
            let cf = cf.unwrap();
            let id: u32 = project.parse().map_err(err)?;
            core::packs::contents_curseforge(&app.dirs, &app.http, &cf, id).await.map_err(err)?
        }
        _ => return Err("unknown source".into()),
    };
    {
        let mut cache = app.pack_contents_cache.lock().unwrap();
        if cache.len() >= 32 {
            cache.clear();
        }
        cache.insert(cache_key, (std::time::Instant::now(), list.clone()));
    }
    Ok(list)
}

#[tauri::command]
pub(crate) async fn install_modrinth_pack(app: State<'_, App>, handle: AppHandle, project: String, version: String, icon: Option<String>) -> R<Instance> {
    cancellable(&app, |cancel| install_modrinth_pack_inner(&app, handle, project, version, icon, cancel)).await
}

pub(crate) async fn install_modrinth_pack_inner(
    app: &App,
    handle: AppHandle,
    project: String,
    version: String,
    icon: Option<String>,
    cancel: core::packs::Cancel,
) -> R<Instance> {
    emit_progress(&handle, "prepare", Progress { done: 0, total: 0 });
    let versions = cancel.run(core::modrinth::versions(&app.http, &project)).await.map_err(err)?;
    let v = versions.iter().find(|v| v.id == version).ok_or("version not found")?;
    let f = core::modrinth::primary_file(v).ok_or("version has no file")?;
    if !core::download::pack_host_allowed(&f.url) || !f.filename.ends_with(".mrpack") {
        return Err("unexpected pack file".into());
    }
    let dest = app.dirs.cache().join(format!("{}.mrpack", v.id));
    let job = core::download::Job { url: f.url.clone(), dest: dest.clone(), sha1: f.hashes.sha1.clone(), size: Some(f.size) };
    let dl = cancel.run(core::download::download_one(&app.http, &job)).await;
    if let Err(e) = dl {
        let _ = tokio::fs::remove_file(&dest).await;
        return Err(err(e));
    }
    let conc = app.settings.lock().await.parallel_downloads as usize;
    let h = handle.clone();
    let inst = core::packs::import_mrpack(&app.dirs, &app.http, &dest, conc, cancel.clone(), move |stage, p| emit_progress(&h, stage, p)).await;
    let _ = tokio::fs::remove_file(&dest).await;
    let mut inst = inst.map_err(err)?;
    let finish: R<Instance> = async {
        inst.source = Some(format!("modrinth:{project}"));
        core::instance::save(&app.dirs, &inst).await.map_err(err)?;
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        emit_progress(&handle, "identify", Progress { done: 0, total: 0 });
        let (_, id_res) = tokio::join!(
            cancel.run(async { apply_pack_icon(app, &inst.id, icon).await; Ok(()) }),
            cancel.run(core::mods::identify(&app.dirs, &app.http, &inst.id))
        );
        if id_res.is_err() && cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        core::instance::get(&app.dirs, &inst.id).await.map_err(err)
    }
    .await;
    if finish.is_err() && cancel.is_cancelled() {
        let _ = core::instance::delete(&app.dirs, &inst.id).await;
    }
    finish
}

struct PackSlotGuard<'a>(&'a std::sync::Mutex<Option<core::packs::Cancel>>);
impl Drop for PackSlotGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = None;
        }
    }
}

/// Runs a modpack installation that the user can abort cooperatively. The worker finishes and cleans
/// up only its own files before the slot is released, never touching unrelated instances.
pub(crate) async fn cancellable<T, Fut>(
    app: &App,
    work: impl FnOnce(core::packs::Cancel) -> Fut,
) -> R<T>
where
    Fut: std::future::Future<Output = R<T>>,
{
    let cancel = core::packs::Cancel::default();
    {
        let mut slot = app.pack_cancel.lock().unwrap();
        if slot.is_some() {
            return Err("Another installation is still running".into());
        }
        *slot = Some(cancel.clone());
    }
    let _guard = PackSlotGuard(&app.pack_cancel);
    work(cancel).await
}

#[tauri::command]
pub(crate) fn cancel_pack_install(app: State<'_, App>) {
    if let Some(cancel) = app.pack_cancel.lock().unwrap().as_ref() {
        cancel.trigger();
    }
}
