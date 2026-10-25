//! Browser-owned host bridge. The muz engine and language remain unmodified.
use std::{cell::RefCell, collections::BTreeMap, path::{Component, Path, PathBuf}, rc::Rc, sync::Arc};
use anyhow::{Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use muz::{audio::{AudioConfig, AudioEngine}, host::HostContext, lang::SourceLoader};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_REQUEST: usize = 96 * 1024 * 1024;
#[derive(Deserialize)]
struct Project { entry: String, files: BTreeMap<String, String>, #[serde(default)] assets: BTreeMap<String, String> }
struct Sources(BTreeMap<PathBuf, String>);
fn mounted(path: &Path) -> Result<PathBuf> {
    let mut parts = Vec::new();
    for part in path.components() {
        match part {
            Component::RootDir | Component::CurDir => {},
            Component::ParentDir => { ensure!(parts.len() > 1, "path escapes project: {}", path.display()); parts.pop(); },
            Component::Normal(p) => parts.push(p.to_owned()),
            _ => bail!("invalid project path: {}", path.display())
        }
    }
    ensure!(parts.first().is_some_and(|p| p == "project"), "path outside project mount");
    let mut result = PathBuf::from("/");
    for part in parts { result.push(part); }
    Ok(result)
}
impl SourceLoader for Sources {
    fn resolve(&self, p: &Path) -> Result<PathBuf> { let p = mounted(p)?; ensure!(self.0.contains_key(&p), "missing module {} (import the project folder or bundle)", p.display()); Ok(p) }
    fn read(&self, p: &Path) -> Result<String> { Ok(self.0.get(&self.resolve(p)?).unwrap().clone()) }
    fn contrib_root(&self) -> Result<PathBuf> { Ok(PathBuf::from("/project/contrib")) }
    fn contrib_modules(&self) -> Vec<String> { self.0.keys().filter_map(|p| p.strip_prefix("/project/").ok()).map(|p| p.to_string_lossy().trim_end_matches(".muz").to_owned()).filter(|s| s.starts_with("contrib/")).collect() }
}
// MemoryAssets owns immutable bytes; this wrapper applies the same normalization as sources.
struct Assets(muz::assets::MemoryAssets);
impl muz::assets::AssetResolver for Assets {
    fn resolve(&self, p: &Path) -> Result<PathBuf> { self.0.resolve(&mounted(p)?) }
    fn resolve_case_insensitive(&self, p: &Path) -> Result<PathBuf> { self.0.resolve_case_insensitive(&mounted(p)?) }
    fn version(&self, p: &Path) -> Result<(u64,u128)> { self.0.version(&mounted(p)?) }
    fn open(&self, p: &Path) -> Result<Box<dyn muz::assets::AssetReader>> { self.0.open(&mounted(p)?) }
}
#[derive(Default)]
struct Host { response: Vec<u8>, blob: Vec<u8>, pcm: Vec<f32>, context: Option<HostContext>, session: Option<muz::Session>, engine: Option<AudioEngine>, rate: u32 }
thread_local! { static HOST: RefCell<Host> = RefCell::new(Host::default()); }

impl Host {
    fn command(&mut self, v: Value) -> Result<Value> {
        match v["command"].as_str().unwrap_or("") {
            "compile" => {
                let project: Project = serde_json::from_value(v["project"].clone())?;
                ensure!(!project.files.is_empty() && project.files.len() <= 500, "project must have 1..500 source files");
                let files = project.files.into_iter().map(|(p,s)| Ok((mounted(&Path::new("/project").join(p))?, s))).collect::<Result<BTreeMap<_,_>>>()?;
                let mut assets = muz::assets::MemoryAssets::default();
                let mut size = 0;
                for (p, b64) in project.assets {
                    let bytes = STANDARD.decode(b64)?; size += bytes.len();
                    ensure!(size <= 64 * 1024 * 1024, "assets exceed 64 MiB");
                    assets.insert(mounted(&Path::new("/project").join(p))?, Arc::from(bytes), 1);
                }
                let context = HostContext { assets: Arc::new(Assets(assets)), ..HostContext::default() };
                let compiled = muz::compile::compile_with_context(&Path::new("/project").join(project.entry), Rc::new(Sources(files)), &context)?;
                let rate = v["rate"].as_u64().unwrap_or(48000) as u32;
                ensure!((8000..=192000).contains(&rate), "invalid sample rate");
                let engine = context.run(|| AudioEngine::new(&compiled.session, AudioConfig { sample_rate: rate as f32, max_frames: 1024, offline: v["offline"].as_bool().unwrap_or(false) }))?;
                let status = engine.status();
                let timeline = muz::audio::transport::TempoTimeline::compile(rate as f64, &compiled.session.transport, &compiled.session.tracks).map_err(anyhow::Error::msg)?;
                // Inspect performed notes after kit expansion, on the engine's tempo timeline.
                let tracks: Vec<_> = compiled.session.tracks.iter().map(|track| {
                    let note = |at: u64, dur: u64, pitch: u8, velocity: f64| {
                        let start = timeline.tick_to_project_frame(at as f64);
                        json!({"at": start, "dur": timeline.tick_to_project_frame((at + dur) as f64) - start, "pitch": pitch, "velocity": velocity})
                    };
                    let notes: Vec<_> = match &track.source {
                        muz::model::TrackSource::Pattern(p) => p.notes.iter().map(|n| note(n.start_ticks, n.duration_ticks, n.key, n.velocity as f64)).collect(),
                        muz::model::TrackSource::Midi(p) => p.imported.notes.iter().filter(|n| p.all_channels || n.channel == p.channel).map(|n| note(n.start_tick, n.duration_ticks, n.key, n.attack_velocity as f64 / 127.0)).collect()
                    };
                    json!({"id": track.id.as_str(), "name": track.name, "notes": notes})
                }).collect();
                let beats = compiled.score.iter().map(|s| muz::music::real(s.pattern.span)).fold(0.0, f64::max);
                let response = json!({"title": compiled.session.extras.title, "bpm": status.transport.bpm, "meter": compiled.session.transport.meter(), "beats": beats, "endTick": status.end_tick, "frames": status.end_project_frame.ceil() as u64, "tail": compiled.session.extras.tail, "tracks": tracks, "diagnostics": compiled.diagnostics, "locations": compiled.locations});
                self.rate = rate; self.context = Some(context); self.session = Some(compiled.session); self.engine = Some(engine);
                Ok(response)
            },
            "start" => { self.engine.as_mut().ok_or_else(|| anyhow::anyhow!("compile first"))?.set_running(true); Ok(json!({})) },
            "release" => { self.engine.as_mut().ok_or_else(|| anyhow::anyhow!("compile first"))?.set_running(false); Ok(json!({})) },
            "reset" => {
                let session = self.session.as_ref().ok_or_else(|| anyhow::anyhow!("compile first"))?;
                self.engine = Some(self.context.as_ref().unwrap().run(|| AudioEngine::new(session, AudioConfig { sample_rate: self.rate as f32, max_frames: 1024, offline: v["offline"].as_bool().unwrap_or(false) }))?);
                self.engine.as_mut().unwrap().set_running(true); Ok(json!({}))
            },
            "render" => {
                let frames = v["frames"].as_u64().unwrap_or(1024) as usize;
                ensure!(frames <= 1024, "render block exceeds 1024 frames");
                self.pcm.resize(frames * 2, 0.0);
                let e = self.engine.as_mut().ok_or_else(|| anyhow::anyhow!("compile first"))?;
                e.render_interleaved(&mut self.pcm, 2)?;
                let s = e.status();
                Ok(json!({"frame": s.transport.project_frame, "tick": s.current_tick, "peak": s.last_peak, "ended": s.ended}))
            },
            "solo" => { let names: Vec<String> = serde_json::from_value(v["tracks"].clone())?; self.engine.as_mut().ok_or_else(|| anyhow::anyhow!("compile first"))?.set_solo(&names)?; Ok(json!({})) },
            "midi" => { self.blob = muz::smf::encode(&muz::smf::export(self.session.as_ref().ok_or_else(|| anyhow::anyhow!("compile first"))?)?)?; Ok(json!({"length": self.blob.len()})) },
            _ => bail!("unknown host command")
        }
    }
}

// The worker is the sole caller. Each returned view is borrowed only until the next call.
#[unsafe(no_mangle)]
pub extern "C" fn muz_alloc(length: usize) -> *mut u8 { if length > MAX_REQUEST { return std::ptr::null_mut(); } Box::into_raw(vec![0u8; length].into_boxed_slice()) as *mut u8 }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn muz_free(ptr: *mut u8, length: usize) { if !ptr.is_null() { unsafe { drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr,length))); } } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn muz_call(ptr: *const u8, length: usize) -> usize {
    HOST.with(|host| {
        let mut host = host.borrow_mut();
        let result = if ptr.is_null() || length > MAX_REQUEST { Err(anyhow::anyhow!("request exceeds host limit")) } else { unsafe { serde_json::from_slice(std::slice::from_raw_parts(ptr,length)) }.map_err(Into::into).and_then(|v| host.command(v)) };
        let response = match result { Ok(value) => json!({"ok":true,"value":value}), Err(e) => json!({"ok":false,"error":format!("{e:#}"), "diagnostic":e.downcast_ref::<muz::diagnostic::Diagnostic>().map(|d| d.to_json())}) };
        host.response = serde_json::to_vec(&response).unwrap(); host.response.len()
    })
}
#[unsafe(no_mangle)] pub extern "C" fn muz_response() -> *const u8 { HOST.with(|h| h.borrow().response.as_ptr()) }
#[unsafe(no_mangle)] pub extern "C" fn muz_pcm() -> *const f32 { HOST.with(|h| h.borrow().pcm.as_ptr()) }
#[unsafe(no_mangle)] pub extern "C" fn muz_blob() -> *const u8 { HOST.with(|h| h.borrow().blob.as_ptr()) }

#[cfg(test)] mod tests {
    use super::*;
    #[test] fn mount_normalizes_without_escape() { assert_eq!(mounted(Path::new("/project/lib/../song.muz")).unwrap(), Path::new("/project/song.muz")); assert!(mounted(Path::new("/project/../secrets")).is_err()); }
}
