//! Android JNI bridge (`cdylib`) for `localbeat-ambient`.
//!
//! Exposes `com.jimboyo.localbeat.ambient.AmbientNative` so the Android app can
//! run the pure-Rust continuous background music generator with zero per-block heap
//! allocations inside the audio render loop.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Mutex;

use jni::JNIEnv;
use jni::objects::{JClass, JFloatArray, JString};
use jni::sys::{JNI_TRUE, jboolean, jfloat, jint, jlong, jstring};
use localbeat_ambient::{
    AmbientController, AmbientEngine, AmbientStatus, Genre, Instrument, InstrumentRoute,
    SAMPLE_RATE, SoundFontCatalog, inspect_soundfont_file,
};
use serde::Serialize;

struct RenderState {
    engine: AmbientEngine,
    scratch: Vec<f32>,
}

struct AmbientSession {
    ctrl: AmbientController,
    render: Mutex<RenderState>,
}

impl AmbientSession {
    fn new(genre_id: i32, intensity: f32) -> Self {
        let ctrl = AmbientController::new(genre_from_id(genre_id), intensity);
        let engine = ctrl.engine();
        AmbientSession {
            ctrl,
            render: Mutex::new(RenderState {
                engine,
                scratch: Vec::with_capacity(4096),
            }),
        }
    }

    #[cfg(test)]
    fn render_into(&self, dst: &mut [f32]) -> usize {
        let even = dst.len() & !1;
        if even == 0 {
            return 0;
        }
        let mut guard = match self.render.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let st = &mut *guard;
        if st.scratch.len() < even {
            st.scratch.resize(even, 0.0);
        }
        let buf = &mut st.scratch[..even];
        st.engine.render_stereo(buf);
        dst[..even].copy_from_slice(buf);
        even / 2
    }
}

pub fn genre_from_id(id: i32) -> Genre {
    match id {
        1 => Genre::Jazz,
        2 => Genre::Rock,
        3 => Genre::Electronic,
        _ => Genre::Classical,
    }
}

pub fn genre_to_id(genre: Genre) -> i32 {
    match genre {
        Genre::Classical => 0,
        Genre::Jazz => 1,
        Genre::Rock => 2,
        Genre::Electronic => 3,
    }
}

#[derive(Serialize)]
struct StatusDto<'a> {
    genre_id: i32,
    genre: Genre,
    genre_label: &'static str,
    intensity: f32,
    intensity_label: &'static str,
    key_name: &'a str,
    bpm: f32,
    section: &'static str,
    sound_engine: &'a str,
    soundfont_loaded: Option<&'a str>,
    using_soundfont: bool,
}

#[derive(Serialize)]
struct PresetDto {
    bank: i32,
    patch: i32,
    name: String,
}

#[derive(Serialize)]
struct CatalogDto {
    is_gm: bool,
    short_tag: String,
    summary: String,
    matched: BTreeMap<String, PresetDto>,
    presets: Vec<PresetDto>,
}

#[derive(Serialize)]
struct KeyResultDto {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct InspectResultDto {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    catalog: Option<CatalogDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub fn status_to_json(status: &AmbientStatus) -> String {
    let dto = StatusDto {
        genre_id: genre_to_id(status.genre),
        genre: status.genre,
        genre_label: status.genre.label(),
        intensity: status.intensity,
        intensity_label: status.intensity_label,
        key_name: &status.key_name,
        bpm: status.bpm,
        section: status.section,
        sound_engine: &status.sound_engine,
        soundfont_loaded: status.soundfont_loaded.as_deref(),
        using_soundfont: status.using_soundfont,
    };
    serde_json::to_string(&dto).unwrap_or_else(|_| "{}".into())
}

fn catalog_to_dto(cat: &SoundFontCatalog) -> CatalogDto {
    let mut matched = BTreeMap::new();
    for inst in Instrument::ALL {
        if let Some(p) = cat.matched_for(inst) {
            matched.insert(
                inst.key().into(),
                PresetDto {
                    bank: p.bank,
                    patch: p.patch,
                    name: p.name.clone(),
                },
            );
        }
    }
    let presets = cat
        .presets
        .iter()
        .map(|p| PresetDto {
            bank: p.bank,
            patch: p.patch,
            name: p.name.clone(),
        })
        .collect();
    CatalogDto {
        is_gm: cat.is_gm,
        short_tag: cat.short_tag(),
        summary: cat.summary(),
        matched,
        presets,
    }
}

pub fn catalog_to_json(cat: &SoundFontCatalog) -> String {
    serde_json::to_string(&catalog_to_dto(cat)).unwrap_or_else(|_| "{}".into())
}

pub fn result_json(res: Result<String, String>) -> String {
    let dto = match res {
        Ok(key) => KeyResultDto {
            ok: true,
            key: Some(key),
            error: None,
        },
        Err(err) => KeyResultDto {
            ok: false,
            key: None,
            error: Some(err),
        },
    };
    serde_json::to_string(&dto).unwrap_or_else(|_| r#"{"ok":false,"error":"serialization failed"}"#.into())
}

pub fn inspect_soundfont_json(path: &Path) -> String {
    let dto = match inspect_soundfont_file(path) {
        Ok(cat) => InspectResultDto {
            ok: true,
            catalog: Some(catalog_to_dto(&cat)),
            error: None,
        },
        Err(e) => InspectResultDto {
            ok: false,
            catalog: None,
            error: Some(format!("{e:#}")),
        },
    };
    serde_json::to_string(&dto).unwrap_or_else(|_| r#"{"ok":false,"error":"serialization failed"}"#.into())
}

pub fn apply_route(ctrl: &AmbientController, inst_key: &str, mode: i32, sf_key: Option<&str>) -> bool {
    let Some(inst) = Instrument::from_key(inst_key) else {
        return false;
    };
    let route = match mode {
        1 => InstrumentRoute::Builtin,
        2 => match sf_key.filter(|s| !s.is_empty()) {
            Some(k) => InstrumentRoute::SoundFont(k.to_string()),
            None => InstrumentRoute::Default,
        },
        _ => InstrumentRoute::Default,
    };
    ctrl.set_instrument_route(inst, route);
    true
}

pub fn apply_preset(ctrl: &AmbientController, inst_key: &str, bank: i32, patch: i32) -> bool {
    let Some(inst) = Instrument::from_key(inst_key) else {
        return false;
    };
    let choice = if bank < 0 { None } else { Some((bank, patch)) };
    ctrl.set_instrument_preset(inst, choice);
    true
}

unsafe fn session_ref<'a>(handle: jlong) -> Option<&'a AmbientSession> {
    if handle == 0 {
        None
    } else {
        Some(unsafe { &*(handle as *const AmbientSession) })
    }
}

fn get_string<'local>(env: &mut JNIEnv<'local>, s: &JString<'local>) -> Option<String> {
    if s.is_null() {
        return None;
    }
    env.get_string(s).ok().map(Into::into)
}

fn to_jstring<'local>(env: &JNIEnv<'local>, s: &str) -> jstring {
    env.new_string(s)
        .map(|js| js.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeSampleRate<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jint {
    SAMPLE_RATE as jint
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeCreate<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    genre_id: jint,
    intensity: jfloat,
) -> jlong {
    catch_unwind(AssertUnwindSafe(|| {
        Box::into_raw(Box::new(AmbientSession::new(genre_id, intensity))) as jlong
    }))
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeDestroy<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    if handle == 0 {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        unsafe { drop(Box::from_raw(handle as *mut AmbientSession)) };
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeSetGenre<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    genre_id: jint,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(session) = unsafe { session_ref(handle) } {
            session.ctrl.set_genre(genre_from_id(genre_id));
        }
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeSetIntensity<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    intensity: jfloat,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(session) = unsafe { session_ref(handle) } {
            session.ctrl.set_intensity(intensity);
        }
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeNextVariation<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(session) = unsafe { session_ref(handle) } {
            session.ctrl.next_variation();
        }
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeSetUseSoundFont<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    enabled: jboolean,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(session) = unsafe { session_ref(handle) } {
            session.ctrl.set_use_soundfont(enabled == JNI_TRUE);
        }
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeRender<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    out: JFloatArray<'local>,
) -> jint {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(session) = (unsafe { session_ref(handle) }) else {
            return -1;
        };
        if out.is_null() {
            return -1;
        }
        let Ok(len) = env.get_array_length(&out) else {
            return -1;
        };
        let even = (len.max(0) as usize) & !1;
        if even == 0 {
            return 0;
        }
        let mut guard = match session.render.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let st = &mut *guard;
        if st.scratch.len() < even {
            st.scratch.resize(even, 0.0);
        }
        st.engine.render_stereo(&mut st.scratch[..even]);
        if env.set_float_array_region(&out, 0, &st.scratch[..even]).is_err() {
            return -1;
        }
        (even / 2) as jint
    }))
    .unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeStatusJson<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jstring {
    catch_unwind(AssertUnwindSafe(|| {
        let json = match unsafe { session_ref(handle) } {
            Some(session) => status_to_json(&session.ctrl.status()),
            None => "{}".into(),
        };
        to_jstring(&env, &json)
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeLoadSoundFont<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    path: JString<'local>,
) -> jstring {
    catch_unwind(AssertUnwindSafe(|| {
        let res = match (unsafe { session_ref(handle) }, get_string(&mut env, &path)) {
            (Some(session), Some(p)) => session
                .ctrl
                .load_soundfont(Path::new(&p))
                .map_err(|e| format!("{e:#}")),
            (None, _) => Err("invalid ambient session".into()),
            (_, None) => Err("missing SoundFont path".into()),
        };
        to_jstring(&env, &result_json(res))
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativePreloadSoundFont<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    path: JString<'local>,
) -> jstring {
    catch_unwind(AssertUnwindSafe(|| {
        let res = match (unsafe { session_ref(handle) }, get_string(&mut env, &path)) {
            (Some(session), Some(p)) => session
                .ctrl
                .preload_soundfont(Path::new(&p))
                .map_err(|e| format!("{e:#}")),
            (None, _) => Err("invalid ambient session".into()),
            (_, None) => Err("missing SoundFont path".into()),
        };
        to_jstring(&env, &result_json(res))
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeSetDefaultSoundFont<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    key: JString<'local>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(session) = unsafe { session_ref(handle) } {
            let parsed = get_string(&mut env, &key).filter(|s| !s.is_empty());
            session.ctrl.set_default_soundfont(parsed);
        }
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeUnloadSoundFont<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    key: JString<'local>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(session) = unsafe { session_ref(handle) }
            && let Some(k) = get_string(&mut env, &key)
        {
            session.ctrl.unload_soundfont(&k);
        }
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeClearSoundFont<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(session) = unsafe { session_ref(handle) } {
            session.ctrl.clear_soundfont();
        }
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeSetInstrumentRoute<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    inst_key: JString<'local>,
    mode: jint,
    sf_key: JString<'local>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(session) = unsafe { session_ref(handle) }
            && let Some(inst) = get_string(&mut env, &inst_key)
        {
            let key = get_string(&mut env, &sf_key);
            apply_route(&session.ctrl, &inst, mode, key.as_deref());
        }
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeSetInstrumentPreset<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    inst_key: JString<'local>,
    bank: jint,
    patch: jint,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(session) = unsafe { session_ref(handle) }
            && let Some(inst) = get_string(&mut env, &inst_key)
        {
            apply_preset(&session.ctrl, &inst, bank, patch);
        }
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_jimboyo_localbeat_ambient_AmbientNative_nativeInspectSoundFontJson<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    path: JString<'local>,
) -> jstring {
    catch_unwind(AssertUnwindSafe(|| {
        let json = match get_string(&mut env, &path) {
            Some(p) => inspect_soundfont_json(Path::new(&p)),
            None => r#"{"ok":false,"error":"missing SoundFont path"}"#.into(),
        };
        to_jstring(&env, &json)
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_renders_and_serializes_status() {
        let session = AmbientSession::new(0, 0.45);
        let mut buf = vec![0.0f32; 2048];
        let frames = session.render_into(&mut buf);
        assert_eq!(frames, 1024);
        assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 0.96));

        session.ctrl.set_genre(Genre::Rock);
        session.ctrl.set_intensity(0.8);
        session.ctrl.next_variation();
        for _ in 0..8 {
            session.render_into(&mut buf);
        }
        let json: serde_json::Value =
            serde_json::from_str(&status_to_json(&session.ctrl.status())).unwrap();
        assert_eq!(json["genre_id"], 2);
        assert_eq!(json["genre_label"], "Rock");
        assert!(json["bpm"].as_f64().is_some());
    }

    #[test]
    fn route_and_preset_helpers_update_controller() {
        let ctrl = AmbientController::new(Genre::Jazz, 0.5);
        assert!(apply_route(&ctrl, "jazz_piano", 2, Some("Rhodes.sf2")));
        assert_eq!(
            ctrl.instrument_route(Instrument::JazzPiano),
            InstrumentRoute::SoundFont("Rhodes.sf2".into())
        );
        assert!(apply_route(&ctrl, "jazz_piano", 1, None));
        assert_eq!(ctrl.instrument_route(Instrument::JazzPiano), InstrumentRoute::Builtin);
        assert!(apply_route(&ctrl, "jazz_piano", 0, None));
        assert_eq!(ctrl.instrument_route(Instrument::JazzPiano), InstrumentRoute::Default);
        assert!(!apply_route(&ctrl, "nonexistent", 0, None));

        assert!(apply_preset(&ctrl, "jazz_drums", 128, 40));
        assert_eq!(ctrl.instrument_preset(Instrument::JazzDrums), Some((128, 40)));
        assert!(apply_preset(&ctrl, "jazz_drums", -1, 0));
        assert_eq!(ctrl.instrument_preset(Instrument::JazzDrums), None);
    }

    #[test]
    fn inspect_missing_soundfont_returns_error_json() {
        let json: serde_json::Value =
            serde_json::from_str(&inspect_soundfont_json(Path::new("no-such-file.sf2"))).unwrap();
        assert_eq!(json["ok"], false);
        assert!(json["error"].as_str().is_some_and(|e| !e.is_empty()));
    }
}
