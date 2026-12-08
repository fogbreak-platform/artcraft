//! Multi-mount `mount_canvas` runtime, shared `Rc<RefCell<ArtcraftApp>>`,
//! `SliceApp` panel views, and `WgpuSetup::Existing` GPU sharing for `fogbreak-hub`.
#![cfg(target_arch = "wasm32")]
#![forbid(unsafe_code)]
#![deny(
  clippy::unwrap_used,
  clippy::expect_used,
  clippy::panic,
  clippy::unimplemented,
  clippy::todo,
  clippy::unreachable
)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use artcraft_native::app::ArtcraftApp;
use eframe::egui_wgpu::{WgpuSetup, WgpuSetupExisting};
use fogbreak_craft_mount::{
  HitTestBox, HitTestResult, MountLifecycleState, MountOptions, MountRegistry, PanelSlice,
  ReadbackVerifiedReceipt, SliceApp, ViewportInputMap,
};
use fogbreak_craft_theme::{EmbeddedChrome, palette};
use js_sys::{Object, Promise, Reflect};
use serde_json::{Value, json};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::future_to_promise;

use crate::host_bridge::{
  self, ENGINE_ID, HostBridge, build_readback_receipt, handle_export, handle_import, hit_test_hub,
  js_to_json, json_to_js, parse_hit_test_box, set_primary_canvas,
};
use crate::theme;

const LOADING_ID: &str = "fogbreak_loading";

thread_local! {
  static SHARED_WGPU: RefCell<Option<WgpuSetupExisting>> = const { RefCell::new(None) };
  static SHARED_STATE: RefCell<Option<Rc<RefCell<SharedHubState>>>> = const { RefCell::new(None) };
}

struct SharedHubState {
  app: Option<Rc<RefCell<ArtcraftApp>>>,
  bridge: Option<HostBridge>,
  primary_canvas: Option<web_sys::HtmlCanvasElement>,
  registry: MountRegistry,
  runners: HashMap<String, eframe::WebRunner>,
  contexts: HashMap<String, egui::Context>,
  slices: HashMap<String, PanelSlice>,
  primary_handle_id: Option<String>,
  dark: bool,
  embedded_chrome: bool,
  sidebar_suppressed: bool,
}

impl SharedHubState {
  fn ensure_initialized(dark: bool, embedded_chrome: bool) -> Rc<RefCell<Self>> {
    SHARED_STATE.with(|slot| {
      if let Some(existing) = slot.borrow().as_ref() {
        return existing.clone();
      }
      let state = Rc::new(RefCell::new(Self {
        app: None,
        bridge: None,
        primary_canvas: None,
        registry: MountRegistry::default(),
        runners: HashMap::new(),
        contexts: HashMap::new(),
        slices: HashMap::new(),
        primary_handle_id: None,
        dark,
        embedded_chrome,
        sidebar_suppressed: false,
      }));
      *slot.borrow_mut() = Some(state.clone());
      state
    })
  }

  fn is_primary(&self, handle_id: &str) -> bool {
    self.primary_handle_id.as_deref() == Some(handle_id)
  }
}

fn query_string() -> String {
  web_sys::window()
    .and_then(|w| w.location().search().ok())
    .unwrap_or_default()
}

#[derive(Clone, Debug)]
struct WebDisplay;

impl eframe::wgpu::rwh::HasDisplayHandle for WebDisplay {
  fn display_handle(&self) -> Result<eframe::wgpu::rwh::DisplayHandle<'_>, eframe::wgpu::rwh::HandleError> {
    Ok(eframe::wgpu::rwh::DisplayHandle::web())
  }
}

async fn ensure_wgpu_existing(
  canvas: &web_sys::HtmlCanvasElement,
  prefer_webgl: bool,
) -> Result<WgpuSetupExisting, String> {
  if let Some(existing) = SHARED_WGPU.with(|slot| slot.borrow().clone()) {
    return Ok(existing);
  }
  let backends = if prefer_webgl {
    eframe::wgpu::Backends::GL
  } else {
    eframe::wgpu::Backends::BROWSER_WEBGPU | eframe::wgpu::Backends::GL
  };
  let descriptor = eframe::wgpu::InstanceDescriptor {
    backends,
    display: Some(Box::new(WebDisplay)),
    ..eframe::wgpu::InstanceDescriptor::new_without_display_handle()
  };
  let instance = eframe::wgpu::util::new_instance_with_webgpu_detection(descriptor).await;
  let surface = instance
    .create_surface(eframe::wgpu::SurfaceTarget::Canvas(canvas.clone()))
    .map_err(|e| format!("wgpu create_surface failed: {e}"))?;
  let adapter = instance
    .request_adapter(&eframe::wgpu::RequestAdapterOptions {
      compatible_surface: Some(&surface),
      ..Default::default()
    })
    .await
    .map_err(|e| format!("wgpu request_adapter failed: {e}"))?;
  drop(surface);

  let limits = if adapter.get_info().backend == eframe::wgpu::Backend::Gl {
    eframe::wgpu::Limits::downlevel_webgl2_defaults().or_worse_values_from(&adapter.limits())
  } else {
    eframe::wgpu::Limits::default().or_worse_values_from(&adapter.limits())
  };
  let (device, queue) = adapter
    .request_device(&eframe::wgpu::DeviceDescriptor {
      label: Some("fogbreak-hub-shared"),
      required_limits: limits,
      ..Default::default()
    })
    .await
    .map_err(|e| format!("wgpu request_device failed: {e}"))?;

  let existing = WgpuSetupExisting {
    instance,
    adapter,
    device,
    queue,
  };
  SHARED_WGPU.with(|slot| *slot.borrow_mut() = Some(existing.clone()));
  Ok(existing)
}

struct HubSliceShell {
  handle_id: String,
  shared: Rc<RefCell<SharedHubState>>,
  panel_slice: PanelSlice,
  embedded_chrome: bool,
  dark: bool,
}

impl SliceApp for HubSliceShell {
  fn engine_id(&self) -> &'static str {
    ENGINE_ID
  }

  fn panel_slice(&self) -> PanelSlice {
    self.panel_slice
  }

  fn set_panel_slice(&mut self, slice: PanelSlice) {
    self.panel_slice = slice;
  }

  fn embedded_chrome(&self) -> bool {
    self.embedded_chrome
  }

  fn set_embedded_chrome(&mut self, embedded: bool) {
    self.embedded_chrome = embedded;
  }

  fn hit_test(&self, query: &HitTestBox) -> HitTestResult {
    let Ok(st) = self.shared.try_borrow() else {
      return HitTestResult {
        engine_id: ENGINE_ID.to_string(),
        panel_slice: self.panel_slice,
        bbox_norm: [query.x, query.y, query.width, query.height],
        hits: Vec::new(),
      };
    };
    let Some(app_rc) = st.app.as_ref() else {
      return HitTestResult {
        engine_id: ENGINE_ID.to_string(),
        panel_slice: self.panel_slice,
        bbox_norm: [query.x, query.y, query.width, query.height],
        hits: Vec::new(),
      };
    };
    let Ok(app) = app_rc.try_borrow() else {
      return HitTestResult {
        engine_id: ENGINE_ID.to_string(),
        panel_slice: self.panel_slice,
        bbox_norm: [query.x, query.y, query.width, query.height],
        hits: Vec::new(),
      };
    };
    hit_test_hub(&app, query, self.panel_slice)
  }

  fn readback_receipt(&self, verb: &str) -> ReadbackVerifiedReceipt {
    let Ok(st) = self.shared.try_borrow() else {
      return ReadbackVerifiedReceipt {
        verb: verb.to_string(),
        engine_id: ENGINE_ID.to_string(),
        verified: false,
        failing_invariants: vec!["state.borrow_available".to_string()],
        revision: 0,
        checksum_sha256: None,
      };
    };
    let Some(app_rc) = st.app.as_ref() else {
      return ReadbackVerifiedReceipt {
        verb: verb.to_string(),
        engine_id: ENGINE_ID.to_string(),
        verified: false,
        failing_invariants: vec!["app.initialized".to_string()],
        revision: 0,
        checksum_sha256: None,
      };
    };
    let Ok(app) = app_rc.try_borrow() else {
      return ReadbackVerifiedReceipt {
        verb: verb.to_string(),
        engine_id: ENGINE_ID.to_string(),
        verified: false,
        failing_invariants: vec!["app.borrow_available".to_string()],
        revision: 0,
        checksum_sha256: None,
      };
    };
    build_readback_receipt(&app, verb)
  }
}

fn map_raw_input(raw: &mut egui::RawInput, input_map: &ViewportInputMap) {
  for ev in &mut raw.events {
    match ev {
      egui::Event::PointerMoved(pos) => {
        let (nx, ny) = input_map.map_pointer(pos.x, pos.y);
        *pos = egui::pos2(nx, ny);
      }
      egui::Event::PointerButton { pos, .. } => {
        let (nx, ny) = input_map.map_pointer(pos.x, pos.y);
        *pos = egui::pos2(nx, ny);
      }
      _ => {}
    }
  }
}

fn has_pointer_press(raw: &egui::RawInput) -> bool {
  raw.events
    .iter()
    .any(|ev| matches!(ev, egui::Event::PointerButton { pressed: true, .. }))
}

fn draw_hub_layers_slice(app: &mut ArtcraftApp, ui: &mut egui::Ui, outliner: bool) {
  let doc = app.inspect_document(Some("full"));
  let ctx = ui.ctx().clone();
  ui.heading(if outliner { "Hub Outliner" } else { "Hub Assets & Layers" });
  ui.separator();
  let page = doc.get("page").and_then(Value::as_str).unwrap_or("Create Image");
  ui.label(format!("Active Surface: {page}"));
  ui.add_space(4.0);
  if let Some(feeds) = doc.get("feeds").and_then(Value::as_object) {
    for (name, count) in feeds {
      let n = count.as_u64().unwrap_or(0);
      ui.horizontal(|ui| {
        if ui.button(format!("{name} ({n})")).clicked() {
          let cmd = match name.as_str() {
            "video" => "nav.video",
            "audio" => "nav.audio",
            "library" => "nav.library",
            _ => "nav.image",
          };
          let _ = app.execute_command(&ctx, cmd, &json!({}));
        }
      });
    }
  }
  if outliner {
    if let Some(models) = doc.get("models").and_then(Value::as_object) {
      ui.separator();
      ui.label("Catalog Models");
      for (modality, count) in models {
        ui.label(format!("  {modality}: {}", count.as_u64().unwrap_or(0)));
      }
    }
  }
  if let Some(sel) = doc.get("selection").and_then(Value::as_array) {
    ui.separator();
    ui.label(format!("Selected Assets: {}", sel.len()));
    for item in sel {
      if let Some(tok) = item.as_str() {
        ui.label(format!("  - {tok}"));
      }
    }
  }
}

fn draw_hub_inspector_slice(app: &mut ArtcraftApp, ui: &mut egui::Ui) {
  let doc = app.inspect_document(Some("full"));
  let ctx = ui.ctx().clone();
  ui.heading("Hub Inspector");
  ui.separator();
  let page = doc.get("page").and_then(Value::as_str).unwrap_or("Create Image");
  let view_mode = doc.get("viewMode").and_then(Value::as_str).unwrap_or("grid");
  ui.label(format!("Page: {page}"));
  ui.label(format!("View Mode: {view_mode}"));
  ui.label(format!("Dirty: {}", app.is_dirty()));
  ui.label(format!("Revision: {}", app.state_revision()));
  ui.separator();
  if let Some(settings) = doc.get("settings") {
    ui.label("Active Settings");
    let pretty = serde_json::to_string_pretty(settings).unwrap_or_default();
    egui::ScrollArea::vertical().show(ui, |ui| {
      ui.monospace(pretty);
    });
  }
  ui.horizontal(|ui| {
    if ui.button("Grid").clicked() {
      let _ = app.execute_command(&ctx, "view.grid", &json!({}));
    }
    if ui.button("List").clicked() {
      let _ = app.execute_command(&ctx, "view.list", &json!({}));
    }
  });
}

fn draw_hub_toolbar_slice(app: &mut ArtcraftApp, ui: &mut egui::Ui) {
  let ctx = ui.ctx().clone();
  ui.heading("Hub Toolbar");
  ui.separator();
  for (label, cmd) in [
    ("Home", "nav.home"),
    ("Image", "nav.image"),
    ("Video", "nav.video"),
    ("Audio", "nav.audio"),
    ("Library", "nav.library"),
    ("Generate", "prompt.generate"),
    ("Clear", "prompt.clear"),
  ] {
    if ui.button(label).clicked() {
      let _ = app.execute_command(&ctx, cmd, &json!({}));
    }
  }
}

impl HubSliceShell {
  fn sync_slice_from_registry(&mut self) -> bool {
    let Ok(st) = self.shared.try_borrow() else {
      return false;
    };
    if let Some(rec) = st.registry.get(&self.handle_id) {
      self.panel_slice = rec.panel_slice;
      self.embedded_chrome = rec.embedded_chrome;
      return rec.state == MountLifecycleState::Mounted;
    }
    false
  }

  fn draw_slice_panel(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame, app: &mut ArtcraftApp) {
    let p = palette(self.dark);
    let fill = egui::Color32::from_rgb(p.background[0], p.background[1], p.background[2]);
    let panel_frame = egui::Frame::NONE.fill(fill).inner_margin(egui::Margin::same(8));
    match self.panel_slice {
      PanelSlice::Layers => {
        egui::CentralPanel::default().frame(panel_frame).show(ui, |ui| {
          draw_hub_layers_slice(app, ui, false);
        });
      }
      PanelSlice::Outliner => {
        egui::CentralPanel::default().frame(panel_frame).show(ui, |ui| {
          draw_hub_layers_slice(app, ui, true);
        });
      }
      PanelSlice::Inspector => {
        egui::CentralPanel::default().frame(panel_frame).show(ui, |ui| {
          draw_hub_inspector_slice(app, ui);
        });
      }
      PanelSlice::Toolbar => {
        egui::CentralPanel::default().frame(panel_frame).show(ui, |ui| {
          draw_hub_toolbar_slice(app, ui);
        });
      }
      PanelSlice::Viewport => {
        let ctx = ui.ctx().clone();
        if app.inspect_ui(&ctx).get("sidebarOpen").and_then(Value::as_bool) == Some(true) {
          let _ = app.execute_command(&ctx, "nav.toggle_sidebar", &json!({}));
        }
        app.step_ui(ui, frame);
      }
      _ => {
        let chrome = if self.embedded_chrome {
          EmbeddedChrome::embedded()
        } else {
          EmbeddedChrome::standalone()
        };
        if chrome.suppress_native_menus() {
          let ctx = ui.ctx().clone();
          let need_collapse = {
            if let Ok(mut st) = self.shared.try_borrow_mut() {
              if !st.sidebar_suppressed {
                st.sidebar_suppressed = true;
                true
              } else {
                false
              }
            } else {
              false
            }
          };
          if need_collapse && app.inspect_ui(&ctx).get("sidebarOpen").and_then(Value::as_bool) == Some(true) {
            let _ = app.execute_command(&ctx, "nav.toggle_sidebar", &json!({}));
          }
        }
        app.step_ui(ui, frame);
      }
    }
  }
}

impl eframe::App for HubSliceShell {
  fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
    let pressed = has_pointer_press(raw);
    let Ok(mut st) = self.shared.try_borrow_mut() else {
      return;
    };
    if pressed {
      st.registry.focus_viewport(&self.handle_id);
    }
    let Some(rec) = st.registry.get(&self.handle_id).cloned() else {
      return;
    };
    if rec.state != MountLifecycleState::Mounted {
      raw.events.clear();
      return;
    }
    map_raw_input(raw, &rec.input_map);
  }

  fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
    if !self.sync_slice_from_registry() {
      return;
    }
    let Ok(st) = self.shared.try_borrow() else {
      return;
    };
    let is_primary = st.is_primary(&self.handle_id);
    if let Some(app_rc) = st.app.as_ref() {
      if let Ok(mut app) = app_rc.try_borrow_mut() {
        if is_primary {
          app.step_logic(ctx);
        }
        if let Some(bridge) = st.bridge.as_ref() {
          bridge.pump(&mut app, ctx);
        }
      }
    }
    theme::apply_palette(ctx, self.dark);
  }

  fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
    if !self.sync_slice_from_registry() {
      return;
    }
    let ctx = ui.ctx().clone();
    theme::apply_palette(&ctx, self.dark);
    let Some(app_rc) = ({
      let Ok(st) = self.shared.try_borrow() else {
        return;
      };
      st.app.clone()
    }) else {
      return;
    };
    let Ok(mut app) = app_rc.try_borrow_mut() else {
      return;
    };
    self.draw_slice_panel(ui, frame, &mut app);
  }

  fn save(&mut self, storage: &mut dyn eframe::Storage) {
    if let Ok(st) = self.shared.try_borrow() {
      if let Some(app_rc) = st.app.as_ref() {
        if let Ok(app) = app_rc.try_borrow() {
          app.save_state(storage);
        }
      }
    }
  }

  fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
    if let Ok(st) = self.shared.try_borrow() {
      if let Some(app_rc) = st.app.as_ref() {
        if let Ok(app) = app_rc.try_borrow() {
          return eframe::App::clear_color(&*app, visuals);
        }
      }
    }
    let c = if self.dark { theme::MONTEREY_SHALE } else { theme::CARMEL_STONE };
    c.to_normalized_gamma_f32()
  }
}

async fn start_runner_on_canvas(
  shared: Rc<RefCell<SharedHubState>>,
  handle_id: String,
  canvas: web_sys::HtmlCanvasElement,
  mount_opts: MountOptions,
) -> Result<(), String> {
  let prefer_webgl = query_string().contains("webgl");
  let existing_gpu = ensure_wgpu_existing(&canvas, prefer_webgl).await?;
  let mut options = eframe::WebOptions::default();
  options.renderer = eframe::Renderer::Wgpu;
  options.wgpu_options.wgpu_setup = WgpuSetup::Existing(existing_gpu);

  let runner = eframe::WebRunner::new();
  {
    let mut st = shared.borrow_mut();
    st.runners.insert(handle_id.clone(), runner.clone());
  }

  let shared_for_cb = shared.clone();
  let hid_for_cb = handle_id.clone();
  let canvas_for_cb = canvas.clone();
  let canvas_for_err = canvas.clone();
  let slice = mount_opts.panel_slice;
  let embedded = mount_opts.embedded_chrome;
  let dark = mount_opts.dark;

  let result = runner
    .start(
      canvas.clone(),
      options,
      Box::new(move |cc| {
        let mut st = shared_for_cb.borrow_mut();
        st.contexts.insert(hid_for_cb.clone(), cc.egui_ctx.clone());
        if st.app.is_none() {
          let app = ArtcraftApp::new(cc);
          st.app = Some(Rc::new(RefCell::new(app)));
        }
        if st.bridge.is_none() {
          set_primary_canvas(&canvas_for_cb);
          let bridge = HostBridge::install(&cc.egui_ctx, canvas_for_cb.clone());
          st.bridge = Some(bridge);
          st.primary_canvas = Some(canvas_for_cb);
        }
        theme::apply_palette(&cc.egui_ctx, dark);
        Ok(Box::new(HubSliceShell {
          handle_id: hid_for_cb,
          shared: shared_for_cb.clone(),
          panel_slice: slice,
          embedded_chrome: embedded,
          dark,
        }))
      }),
    )
    .await;

  if let Some(el) = web_sys::window().and_then(|w| w.document()).and_then(|d| d.get_element_by_id(LOADING_ID)) {
    match &result {
      Ok(()) => el.remove(),
      Err(e) => {
        let msg = format!("{e:?}");
        el.set_text_content(Some(&format!("Fogbreak Hub failed to start: {msg}. A browser with WebGPU or WebGL2 is required.")));
        host_bridge::emit_event(Some(&canvas_for_err), "failed", &json!({ "error": msg }));
      }
    }
  } else if let Err(ref e) = result {
    host_bridge::emit_event(Some(&canvas_for_err), "failed", &json!({ "error": format!("{e:?}") }));
  }

  result.map_err(|e| format!("WebRunner start failed: {e:?}"))
}

fn build_mount_handle_js(
  shared: Rc<RefCell<SharedHubState>>,
  handle_id: String,
  initial_slice: PanelSlice,
) -> Object {
  let handle = Object::new();
  let _ = Reflect::set(&handle, &"handleId".into(), &JsValue::from_str(&handle_id));
  let _ = Reflect::set(&handle, &"engineId".into(), &JsValue::from_str(ENGINE_ID));
  let _ = Reflect::set(&handle, &"panelSlice".into(), &JsValue::from_str(initial_slice.as_str()));
  let _ = Reflect::set(&handle, &"state".into(), &JsValue::from_str("mounted"));

  attach_lifecycle_methods(&handle, &shared, &handle_id);
  attach_rpc_methods(&handle, &shared, &handle_id);
  handle
}

fn attach_lifecycle_methods(handle: &Object, shared: &Rc<RefCell<SharedHubState>>, handle_id: &str) {
  let sh = shared.clone();
  let hid = handle_id.to_string();
  let h_park = handle.clone();
  let park_fn = Closure::<dyn Fn() -> Promise>::new(move || {
    let sh = sh.clone();
    let hid = hid.clone();
    let h_obj = h_park.clone();
    future_to_promise(async move {
      let runner = {
        let mut st = sh.borrow_mut();
        st.registry.park(&hid);
        st.runners.remove(&hid)
      };
      if let Some(r) = runner {
        r.destroy();
      }
      let _ = Reflect::set(&h_obj, &"state".into(), &JsValue::from_str("parked"));
      Ok(JsValue::UNDEFINED)
    })
  });
  let _ = Reflect::set(handle, &"park".into(), park_fn.as_ref().unchecked_ref());
  park_fn.forget();

  let sh = shared.clone();
  let hid = handle_id.to_string();
  let h_res = handle.clone();
  let resume_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(move |canvas_val: JsValue| {
    let sh = sh.clone();
    let hid = hid.clone();
    let h_obj = h_res.clone();
    future_to_promise(async move {
      let canvas = canvas_val
        .dyn_into::<web_sys::HtmlCanvasElement>()
        .map_err(|_| JsValue::from_str("resume requires an HTMLCanvasElement"))?;
      let opts = {
        let mut st = sh.borrow_mut();
        st.registry.resume(&hid);
        let rec = st.registry.get(&hid).cloned();
        MountOptions {
          engine_id: ENGINE_ID.to_string(),
          panel_slice: rec.as_ref().map_or(PanelSlice::Full, |r| r.panel_slice),
          embedded_chrome: rec.as_ref().is_none_or(|r| r.embedded_chrome),
          dark: st.dark,
          device_pixel_ratio: rec.as_ref().map_or(1.0, |r| r.input_map.dpr),
          viewport_id: rec.as_ref().map_or_else(|| hid.clone(), |r| r.input_map.viewport_id.clone()),
          ..MountOptions::default()
        }
      };
      start_runner_on_canvas(sh, hid, canvas, opts).await.map_err(|e| JsValue::from_str(&e))?;
      let _ = Reflect::set(&h_obj, &"state".into(), &JsValue::from_str("mounted"));
      Ok(JsValue::UNDEFINED)
    })
  });
  let _ = Reflect::set(handle, &"resume".into(), resume_fn.as_ref().unchecked_ref());
  resume_fn.forget();

  let sh = shared.clone();
  let hid = handle_id.to_string();
  let resize_fn = Closure::<dyn Fn(f32, f32, JsValue)>::new(move |w: f32, h: f32, dpr_val: JsValue| {
    let dpr = dpr_val.as_f64().unwrap_or(1.0) as f32;
    if let Ok(mut st) = sh.try_borrow_mut() {
      st.registry.resize(&hid, w, h, dpr);
      if let Some(ctx) = st.contexts.get(&hid) {
        ctx.request_repaint();
      }
    }
  });
  let _ = Reflect::set(handle, &"resize".into(), resize_fn.as_ref().unchecked_ref());
  resize_fn.forget();

  let sh = shared.clone();
  let hid = handle_id.to_string();
  let h_slice = handle.clone();
  let slice_fn = Closure::<dyn Fn(String)>::new(move |slice_name: String| {
    if let Some(slice) = PanelSlice::parse(&slice_name) {
      if let Ok(mut st) = sh.try_borrow_mut() {
        st.registry.set_panel_slice(&hid, slice);
        st.slices.insert(hid.clone(), slice);
        let _ = Reflect::set(&h_slice, &"panelSlice".into(), &JsValue::from_str(slice.as_str()));
        if let Some(ctx) = st.contexts.get(&hid) {
          ctx.request_repaint();
        }
      }
    }
  });
  let _ = Reflect::set(handle, &"setPanelSlice".into(), slice_fn.as_ref().unchecked_ref());
  slice_fn.forget();

  let sh = shared.clone();
  let hid = handle_id.to_string();
  let h_disp = handle.clone();
  let dispose_fn = Closure::<dyn Fn() -> Promise>::new(move || {
    let sh = sh.clone();
    let hid = hid.clone();
    let h_obj = h_disp.clone();
    future_to_promise(async move {
      let runner = {
        let mut st = sh.borrow_mut();
        st.registry.dispose(&hid);
        st.contexts.remove(&hid);
        st.slices.remove(&hid);
        if st.primary_handle_id.as_deref() == Some(hid.as_str()) {
          st.primary_handle_id = st.registry.active_handles().first().map(|r| r.handle_id.clone());
        }
        st.runners.remove(&hid)
      };
      if let Some(r) = runner {
        r.destroy();
      }
      let _ = Reflect::set(&h_obj, &"state".into(), &JsValue::from_str("disposed"));
      Ok(JsValue::UNDEFINED)
    })
  });
  let _ = Reflect::set(handle, &"dispose".into(), dispose_fn.as_ref().unchecked_ref());
  dispose_fn.forget();
}

fn dispatch_hub_rpc(
  shared: &Rc<RefCell<SharedHubState>>,
  handle_id: &str,
  method: &str,
  params: &Value,
) -> Result<Value, String> {
  let st = shared.try_borrow().map_err(|_| "hub state busy".to_owned())?;
  let ctx = st
    .contexts
    .get(handle_id)
    .cloned()
    .or_else(|| st.contexts.values().next().cloned())
    .ok_or_else(|| "Fogbreak Hub context unavailable".to_owned())?;
  let slice = st.slices.get(handle_id).copied().unwrap_or(PanelSlice::Full);
  let canvas = st.primary_canvas.clone();
  let app_rc = st.app.as_ref().ok_or_else(|| "Fogbreak Hub app unavailable".to_owned())?;
  let mut app = app_rc.try_borrow_mut().map_err(|_| "hub app busy".to_owned())?;

  match method {
    "ping" => Ok(json!({ "ok": true, "engine": ENGINE_ID, "version": env!("CARGO_PKG_VERSION") })),
    "engine.commands" | "commands.list" | "listCommands" => {
      let filter = params.get("filter").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_ascii_lowercase);
      let out: Vec<Value> = ArtcraftApp::commands_list()
        .iter()
        .filter(|c| match filter.as_deref() {
          Some(f) => c.id.to_ascii_lowercase().contains(f) || c.label.to_ascii_lowercase().contains(f) || c.menu.to_ascii_lowercase().contains(f),
          None => true,
        })
        .map(|c| json!({ "id": c.id, "label": c.label, "menu": c.menu, "shortcut": c.shortcut, "enabled": true, "params": c.params }))
        .collect();
      Ok(Value::Array(out))
    }
    "commands.describe" | "command.describe" | "describeCommand" => {
      let id = params.get("id").or_else(|| params.get("command")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| "missing `id`".to_owned())?;
      let spec = ArtcraftApp::describe_command(id).ok_or_else(|| format!("unknown command `{id}`"))?;
      Ok(json!({ "id": spec.id, "label": spec.label, "menu": spec.menu, "shortcut": spec.shortcut, "params": spec.params }))
    }
    "selection.hitTest" => {
      let q = parse_hit_test_box(params, slice);
      serde_json::to_value(hit_test_hub(&app, &q, slice)).map_err(|e| e.to_string())
    }
    "beforeStop.readbackReceipt" => {
      let verb = params.get("verb").and_then(Value::as_str).unwrap_or("batch");
      serde_json::to_value(build_readback_receipt(&app, verb)).map_err(|e| e.to_string())
    }
    "io.import" | "doc.open" | "file.open" | "open" => handle_import(&mut app, &ctx, canvas.as_ref(), params),
    "io.export" => handle_export(&app, canvas.as_ref(), params),
    "engine.execute" | "execute" | "executeCommand" => {
      let id = params.get("command").and_then(Value::as_str).unwrap_or("");
      let sub = params.get("params").cloned().unwrap_or_else(|| json!({}));
      app.execute_command(&ctx, id, &sub)
    }
    other => app.execute_command(&ctx, other, params),
  }
}

fn attach_rpc_methods(handle: &Object, shared: &Rc<RefCell<SharedHubState>>, handle_id: &str) {
  let sh = shared.clone();
  let hid = handle_id.to_string();
  let exec_fn = Closure::<dyn Fn(String, JsValue) -> Promise>::new(move |command: String, params: JsValue| {
    let body = json!({ "command": command, "params": js_to_json(&params) });
    let res = dispatch_hub_rpc(&sh, &hid, "engine.execute", &body);
    future_to_promise(async move {
      match res {
        Ok(v) => Ok(json_to_js(&v)),
        Err(e) => Err(JsValue::from_str(&e)),
      }
    })
  });
  let _ = Reflect::set(handle, &"execute".into(), exec_fn.as_ref().unchecked_ref());
  exec_fn.forget();

  let sh = shared.clone();
  let hid = handle_id.to_string();
  let rpc_fn = Closure::<dyn Fn(String, JsValue) -> Promise>::new(move |method: String, params: JsValue| {
    let parsed = js_to_json(&params);
    let res = dispatch_hub_rpc(&sh, &hid, &method, &parsed);
    future_to_promise(async move {
      match res {
        Ok(v) => Ok(json_to_js(&v)),
        Err(e) => Err(JsValue::from_str(&e)),
      }
    })
  });
  let _ = Reflect::set(handle, &"rpc".into(), rpc_fn.as_ref().unchecked_ref());
  rpc_fn.forget();
}

pub fn mount_canvas(canvas: web_sys::HtmlCanvasElement, opts: JsValue) -> Promise {
  let mut parsed = MountOptions::from_json(&js_to_json(&opts));
  if parsed.engine_id.is_empty() {
    parsed.engine_id = ENGINE_ID.to_string();
  }
  if opts.is_undefined() || opts.is_null() {
    parsed.dark = theme::initial_dark_mode();
  }
  theme::sync_document_theme(parsed.dark);

  future_to_promise(async move {
    if canvas.tag_name().eq_ignore_ascii_case("IFRAME") {
      return Err(JsValue::from_str("Refusing to mount on an <iframe>; use <canvas data-host=\"page\">."));
    }
    let shared = SharedHubState::ensure_initialized(parsed.dark, parsed.embedded_chrome);
    let record = {
      let mut st = shared.borrow_mut();
      let rec = st.registry.mount(&parsed);
      if st.primary_handle_id.is_none() || rec.panel_slice == PanelSlice::Full {
        st.primary_handle_id = Some(rec.handle_id.clone());
      }
      st.slices.insert(rec.handle_id.clone(), rec.panel_slice);
      rec
    };
    let _ = canvas.set_attribute("data-host", "page");
    let _ = canvas.set_attribute("data-engine", ENGINE_ID);
    let _ = canvas.set_attribute("data-mount-handle", &record.handle_id);
    let _ = canvas.set_attribute("data-panel-slice", record.panel_slice.as_str());
    let _ = canvas.set_attribute("data-embedded-chrome", if record.embedded_chrome { "true" } else { "false" });

    start_runner_on_canvas(shared.clone(), record.handle_id.clone(), canvas, parsed)
      .await
      .map_err(|e| JsValue::from_str(&e))?;

    let handle = build_mount_handle_js(shared, record.handle_id, record.panel_slice);
    Ok(handle.into())
  })
}
