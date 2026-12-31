//! WGPU device, queue, and GPU context management for terminal rendering.

use parking_lot::{Mutex, ReentrantMutex};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};

use super::atlas::{GlyphAtlasKey, SharedGlyphAtlas};
use super::launch_guard::{self, LaunchAdapterPolicy};
use super::pipeline::RenderPipelines;
use crate::error::NativeTerminalError;

// Serialize wgpu instance create/destroy and adapter/device acquisition.
// The Vulkan loader is not thread-safe until its first call returns. Parallel
// `vkEnumerateInstanceExtensionProperties` (shared_surface_instance racing
// GpuContext::new, which libtest does) jumps through a null ICD dispatch
// and SIGSEGVs at address 0. Frame submission stays outside this lock.
// Reentrant because a failed acquire drops `OwnedInstance` on the thread that
// already holds the lock.
static INSTANCE_LIFECYCLE: ReentrantMutex<()> = ReentrantMutex::new(());

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static FORCE_ADAPTER_UNAVAILABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test seam: while the returned guard lives, adapter requests on this thread fail as if the
/// machine had no GPU adapter.
#[cfg(any(test, feature = "test-support"))]
pub struct ForcedAdapterFailure(());

#[cfg(any(test, feature = "test-support"))]
impl Drop for ForcedAdapterFailure {
    fn drop(&mut self) {
        FORCE_ADAPTER_UNAVAILABLE.with(|forced| forced.set(false));
    }
}

/// Debug builds honor `FERRYX_FORCE_NO_GPU_ADAPTER` so the DOM fallback can be exercised on a
/// machine that does have a GPU. Release builds ignore it.
fn adapter_forced_unavailable() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if FORCE_ADAPTER_UNAVAILABLE.with(|forced| forced.get()) {
        return true;
    }
    cfg!(debug_assertions) && std::env::var_os("FERRYX_FORCE_NO_GPU_ADAPTER").is_some()
}

fn forced_adapter_error() -> NativeTerminalError {
    NativeTerminalError::GpuAdapterUnavailable(
        "GPU adapter disabled by FERRYX_FORCE_NO_GPU_ADAPTER or the test seam".into(),
    )
}

// Latched the first time a window surface reports no usable format for the shared adapter.
// The shared adapter is cached for the process lifetime, so the result holds for this launch.
// Tests keep the latch per thread, cleared by a guard, so one test cannot affect another.
#[cfg(not(any(test, feature = "test-support")))]
static SURFACE_PRESENTATION_UNSUPPORTED: OnceLock<String> = OnceLock::new();

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static SURFACE_PRESENTATION_UNSUPPORTED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Test seam: clears this thread's surface-presentation latch when dropped.
#[cfg(any(test, feature = "test-support"))]
pub struct SurfacePresentationLatchReset(());

#[cfg(any(test, feature = "test-support"))]
impl Drop for SurfacePresentationLatchReset {
    fn drop(&mut self) {
        SURFACE_PRESENTATION_UNSUPPORTED.with(|latch| latch.borrow_mut().take());
    }
}

#[cfg(not(any(test, feature = "test-support")))]
fn latch_surface_presentation_unsupported(message: &str) {
    let _ = SURFACE_PRESENTATION_UNSUPPORTED.set(message.to_owned());
}

#[cfg(any(test, feature = "test-support"))]
fn latch_surface_presentation_unsupported(message: &str) {
    SURFACE_PRESENTATION_UNSUPPORTED.with(|latch| {
        latch.borrow_mut().get_or_insert_with(|| message.to_owned());
    });
}

#[cfg(not(any(test, feature = "test-support")))]
fn surface_presentation_unsupported() -> Option<String> {
    SURFACE_PRESENTATION_UNSUPPORTED.get().cloned()
}

#[cfg(any(test, feature = "test-support"))]
fn surface_presentation_unsupported() -> Option<String> {
    SURFACE_PRESENTATION_UNSUPPORTED.with(|latch| latch.borrow().clone())
}

/// Picks the terminal surface format, or reports that this adapter cannot present to a window.
///
/// A driverless host can still hand out a software fallback adapter whose surface capabilities
/// list no formats. Every frame would then fail, leaving a blank pane, so the failure is typed
/// as renderer-unavailable and latched for the probe that gates new attaches.
fn presentable_surface_format(
    formats: &[wgpu::TextureFormat],
    adapter_info: &wgpu::AdapterInfo,
) -> Result<wgpu::TextureFormat, NativeTerminalError> {
    preferred_terminal_surface_format(formats).ok_or_else(|| {
        let message = format!(
            "Surface does not support standard 8-bit RGBA/BGRA formats (adapter {:?}, {:?} on {:?}, {} surface formats)",
            adapter_info.name,
            adapter_info.device_type,
            adapter_info.backend,
            formats.len(),
        );
        latch_surface_presentation_unsupported(&message);
        NativeTerminalError::GpuSurfaceUnsupported(message)
    })
}

struct OwnedInstance(Option<wgpu::Instance>);

impl Drop for OwnedInstance {
    fn drop(&mut self) {
        let _guard = INSTANCE_LIFECYCLE.lock();
        // Drop the value here: automatic field drop would run after the guard unlocks.
        drop(self.0.take());
    }
}

/// The passes write premultiplied color. Metal reports a layer that keeps its alpha as
/// `PostMultiplied`, although Core Animation composites it as premultiplied.
fn surface_alpha_mode(
    alpha_modes: &[wgpu::CompositeAlphaMode],
    translucent: bool,
) -> wgpu::CompositeAlphaMode {
    let preferred: &[wgpu::CompositeAlphaMode] = if translucent {
        &[
            wgpu::CompositeAlphaMode::PreMultiplied,
            wgpu::CompositeAlphaMode::PostMultiplied,
        ]
    } else {
        &[wgpu::CompositeAlphaMode::Opaque]
    };
    preferred
        .iter()
        .copied()
        .find(|alpha_mode| alpha_modes.contains(alpha_mode))
        .unwrap_or(wgpu::CompositeAlphaMode::Auto)
}

/// Selects a surface format that preserves the renderer's configured terminal color values.
///
/// Theme and cell colors enter the renderer as encoded 8-bit sRGB code values (`u8 / 255`).
/// Rendering those values directly to an `*Srgb` attachment applies a second linear-to-sRGB
/// transfer on store, which visibly lifts dark backgrounds and washes out ANSI colors. Prefer
/// a non-sRGB UNORM attachment so the configured code values reach the display unchanged.
fn preferred_terminal_surface_format(
    formats: &[wgpu::TextureFormat],
) -> Option<wgpu::TextureFormat> {
    [
        wgpu::TextureFormat::Bgra8Unorm,
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::TextureFormat::Bgra8UnormSrgb,
        wgpu::TextureFormat::Rgba8UnormSrgb,
    ]
    .into_iter()
    .find(|candidate| formats.contains(candidate))
}

/// Selects the preferred adapter index under `policy`.
///
/// In recovery mode (or when `avoid_adapter` is set), prefer an alternate hardware
/// adapter before falling back to a software/CPU adapter, and only use the avoided
/// adapter as a last resort when no other adapter exists.
fn select_adapter_index(
    infos: &[wgpu::AdapterInfo],
    policy: &LaunchAdapterPolicy,
) -> Option<usize> {
    if infos.is_empty() {
        return None;
    }
    let is_avoided = |info: &wgpu::AdapterInfo| {
        policy
            .avoid_adapter
            .as_deref()
            .is_some_and(|avoid| info.name.eq_ignore_ascii_case(avoid))
    };
    let is_cpu = |info: &wgpu::AdapterInfo| info.device_type == wgpu::DeviceType::Cpu;

    if policy.force_recovery || policy.avoid_adapter.is_some() {
        // 1. Alternate hardware adapter not matching `avoid_adapter`.
        if let Some(idx) = infos.iter().position(|i| !is_cpu(i) && !is_avoided(i)) {
            return Some(idx);
        }
        // 2. Any software/CPU fallback adapter.
        if let Some(idx) = infos.iter().position(is_cpu) {
            return Some(idx);
        }
        // 3. Last resort: reuse index 0 so startup can still proceed.
        return Some(0);
    }

    infos.iter().position(|i| !is_cpu(i)).or(Some(0))
}

/// Captures the GPU errors the current thread causes until [`GpuErrorScope::finish`].
///
/// Every terminal and remote desktop surface shares one device, so an error must reach the frame
/// that caused it and no other. wgpu keeps error scopes per thread: create, use and finish one on
/// the same thread.
pub struct GpuErrorScope {
    // wgpu requires reverse pop order; fields drop in declaration order, last pushed first.
    internal: wgpu::ErrorScopeGuard,
    out_of_memory: wgpu::ErrorScopeGuard,
    validation: wgpu::ErrorScopeGuard,
}

impl GpuErrorScope {
    /// Returns the first GPU error captured since the scope was created.
    pub fn finish(self) -> Result<(), NativeTerminalError> {
        let Self {
            internal,
            out_of_memory,
            validation,
        } = self;
        // Native scopes resolve immediately; nothing here waits for the GPU.
        let internal = pollster::block_on(internal.pop());
        let out_of_memory = pollster::block_on(out_of_memory.pop());
        let validation = pollster::block_on(validation.pop());
        match validation.or(out_of_memory).or(internal) {
            Some(error) => Err(NativeTerminalError::GpuPipelineError(error.to_string())),
            None => Ok(()),
        }
    }
}

/// Encapsulated GPU context managing wgpu Instance, Adapter, Device, and Queue.
#[derive(Clone)]
pub struct GpuContext {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pipelines: Arc<OnceLock<Arc<RenderPipelines>>>,
    // Weak: an atlas lives exactly as long as some renderer holds it.
    glyph_atlases: Arc<Mutex<HashMap<GlyphAtlasKey, Weak<Mutex<SharedGlyphAtlas>>>>>,
    pub device: Arc<wgpu::Device>,
    pub queue: Arc<wgpu::Queue>,
    pub adapter_info: wgpu::AdapterInfo,
    // Last field: all context-owned handles release before the retained instance.
    // Cloned contexts retain the same owner until their last release.
    _owned_instance: Option<Arc<OwnedInstance>>,
}

impl GpuContext {
    #[cfg(any(test, feature = "test-support"))]
    pub fn force_adapter_unavailable_for_test() -> ForcedAdapterFailure {
        FORCE_ADAPTER_UNAVAILABLE.with(|forced| forced.set(true));
        ForcedAdapterFailure(())
    }

    /// Reports a forced adapter failure (test seam or debug env override) on the calling thread.
    pub fn check_forced_adapter_failure() -> Result<(), NativeTerminalError> {
        if adapter_forced_unavailable() {
            Err(forced_adapter_error())
        } else {
            Ok(())
        }
    }

    /// Reports that a window surface already proved the shared adapter cannot present.
    ///
    /// Checked by the attach probe and by bounds updates, so the pane that hit the failure and
    /// every later pane receive `NATIVE_RENDERER_UNAVAILABLE` instead of a blank surface.
    pub fn check_surface_presentation() -> Result<(), NativeTerminalError> {
        match surface_presentation_unsupported() {
            Some(message) => Err(NativeTerminalError::GpuSurfaceUnsupported(message)),
            None => Ok(()),
        }
    }

    /// Test seam: latches "surface cannot present" on this thread, as a format-less surface
    /// would, until the returned guard drops.
    #[cfg(any(test, feature = "test-support"))]
    pub fn latch_surface_unsupported_for_test(
        formats: &[wgpu::TextureFormat],
        adapter_info: &wgpu::AdapterInfo,
    ) -> (NativeTerminalError, SurfacePresentationLatchReset) {
        let reset = SurfacePresentationLatchReset(());
        let error = presentable_surface_format(formats, adapter_info)
            .expect_err("test seam expects a surface without standard formats");
        (error, reset)
    }

    // Share one process-lifetime instance across production surfaces only.
    // Independent contexts use separate instances so they do not share one EGL context.
    pub fn shared_surface_instance() -> wgpu::Instance {
        static INSTANCE: OnceLock<wgpu::Instance> = OnceLock::new();
        if let Some(instance) = INSTANCE.get() {
            return instance.clone();
        }
        // Lock before OnceLock init so a waiter never holds the OnceLock while
        // blocked on the lifecycle lock (that deadlocks against the inverse order).
        let _guard = INSTANCE_LIFECYCLE.lock();
        INSTANCE
            .get_or_init(|| {
                wgpu::Instance::new(wgpu::InstanceDescriptor {
                    backends: wgpu::Backends::all(),
                    ..wgpu::InstanceDescriptor::new_without_display_handle()
                })
            })
            .clone()
    }

    pub fn shared_surface_context() -> Result<Self, NativeTerminalError> {
        if adapter_forced_unavailable() {
            return Err(forced_adapter_error());
        }
        static CONTEXT: OnceLock<Result<GpuContext, NativeTerminalError>> = OnceLock::new();
        if let Some(context) = CONTEXT.get() {
            return context.clone();
        }
        let _guard = INSTANCE_LIFECYCLE.lock();
        CONTEXT
            .get_or_init(|| {
                let policy = launch_guard::adapter_policy();
                Self::with_instance_and_policy(Self::shared_surface_instance(), &policy)
            })
            .clone()
    }

    /// Initializes a real wgpu device and queue, selecting the primary native backend.
    pub fn new() -> Result<Self, NativeTerminalError> {
        Self::new_with_policy(&LaunchAdapterPolicy::default())
    }

    /// Initializes a real wgpu device and queue honoring `policy` for crash recovery.
    pub fn new_with_policy(policy: &LaunchAdapterPolicy) -> Result<Self, NativeTerminalError> {
        let _guard = INSTANCE_LIFECYCLE.lock();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            flags: wgpu::InstanceFlags::default(),
            backend_options: wgpu::BackendOptions::default(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let owner = Arc::new(OwnedInstance(Some(instance.clone())));
        Self::with_owned_instance(Some(owner), instance, policy)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_instance(instance: wgpu::Instance) -> Result<Self, NativeTerminalError> {
        Self::with_owned_instance(None, instance, &LaunchAdapterPolicy::default())
    }

    pub fn with_instance_and_policy(
        instance: wgpu::Instance,
        policy: &LaunchAdapterPolicy,
    ) -> Result<Self, NativeTerminalError> {
        Self::with_owned_instance(None, instance, policy)
    }

    fn with_owned_instance(
        // Arguments drop in reverse order on failure, after local adapter/device handles.
        owned_instance: Option<Arc<OwnedInstance>>,
        instance: wgpu::Instance,
        policy: &LaunchAdapterPolicy,
    ) -> Result<Self, NativeTerminalError> {
        // request_adapter / request_device are still loader init, not frame work.
        let _guard = INSTANCE_LIFECYCLE.lock();
        if adapter_forced_unavailable() {
            return Err(forced_adapter_error());
        }
        let adapter = if policy.force_recovery || policy.avoid_adapter.is_some() {
            let candidates = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all()));
            let infos: Vec<wgpu::AdapterInfo> =
                candidates.iter().map(wgpu::Adapter::get_info).collect();
            if let Some(idx) = select_adapter_index(&infos, policy) {
                candidates.into_iter().nth(idx)
            } else {
                None
            }
            .or_else(|| {
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::default(),
                    compatible_surface: None,
                    force_fallback_adapter: true,
                    ..Default::default()
                }))
                .ok()
            })
            .or_else(|| {
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: None,
                    force_fallback_adapter: false,
                    ..Default::default()
                }))
                .ok()
            })
            .ok_or_else(|| {
                NativeTerminalError::GpuAdapterUnavailable(
                    "No compatible GPU adapter found for native terminal renderer in recovery mode"
                        .into(),
                )
            })?
        } else {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: None,
                force_fallback_adapter: false,
                ..Default::default()
            }))
            .or_else(|_| {
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::default(),
                    compatible_surface: None,
                    force_fallback_adapter: true,
                    ..Default::default()
                }))
            })
            .map_err(|e| {
                NativeTerminalError::GpuAdapterUnavailable(format!(
                    "No compatible GPU adapter found for native terminal renderer: {e}"
                ))
            })?
        };

        let adapter_info = adapter.get_info();
        launch_guard::record_selected_adapter(
            &adapter_info.name,
            adapter_info.device_type == wgpu::DeviceType::Cpu,
        );

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("Ferryx Native Terminal Device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            memory_hints: wgpu::MemoryHints::Performance,
            ..Default::default()
        }))
        .map_err(|e| NativeTerminalError::GpuDeviceUnavailable(e.to_string()))?;

        device.on_uncaptured_error(Arc::new(|error| {
            tracing::warn!(%error, "GPU error outside any frame");
        }));

        Ok(Self {
            instance,
            adapter,
            pipelines: Arc::new(OnceLock::new()),
            glyph_atlases: Arc::new(Mutex::new(HashMap::new())),
            device: Arc::new(device),
            queue: Arc::new(queue),
            adapter_info,
            _owned_instance: owned_instance,
        })
    }

    /// Returns the cached terminal render pipelines for this GPU device, compiling them once.
    pub fn render_pipelines(&self) -> Arc<RenderPipelines> {
        Arc::clone(
            self.pipelines
                .get_or_init(|| Arc::new(RenderPipelines::new(&self.device))),
        )
    }

    /// Returns the glyph atlas every renderer on this device with `key` shares, creating it
    /// when no live renderer holds one.
    pub fn shared_glyph_atlas(&self, key: GlyphAtlasKey) -> Arc<Mutex<SharedGlyphAtlas>> {
        let mut atlases = self.glyph_atlases.lock();
        atlases.retain(|_, atlas| atlas.strong_count() > 0);
        if let Some(atlas) = atlases.get(&key).and_then(Weak::upgrade) {
            return atlas;
        }
        let pipelines = self.render_pipelines();
        let atlas = Arc::new(Mutex::new(SharedGlyphAtlas::new(
            &self.device,
            &pipelines.atlas_layout,
        )));
        atlases.insert(key, Arc::downgrade(&atlas));
        atlas
    }

    /// Creates a native window render surface using the same WGPU instance.
    pub fn create_surface<'a>(
        &self,
        target: impl Into<wgpu::SurfaceTarget<'a>>,
    ) -> Result<wgpu::Surface<'a>, NativeTerminalError> {
        self.instance.create_surface(target).map_err(|e| {
            NativeTerminalError::GpuPipelineError(format!("Surface create error: {e}"))
        })
    }

    /// Configures a native surface with exact supported matching format and dimensions.
    pub fn configure_surface(
        &self,
        surface: &wgpu::Surface,
        width: u32,
        height: u32,
        translucent: bool,
    ) -> Result<wgpu::TextureFormat, NativeTerminalError> {
        let cap = surface.get_capabilities(&self.adapter);
        let format = presentable_surface_format(&cap.formats, &self.adapter_info)?;

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: width.max(1),
            height: height.max(1),
            present_mode: wgpu::PresentMode::AutoVsync,
            desired_maximum_frame_latency: 2,
            alpha_mode: surface_alpha_mode(&cap.alpha_modes, translucent),
            view_formats: vec![],
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        let errors = self.error_scope();
        surface.configure(&self.device, &config);
        errors.finish()?;
        Ok(format)
    }

    /// Starts capturing the GPU errors this thread causes on the shared device.
    pub fn error_scope(&self) -> GpuErrorScope {
        let validation = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let out_of_memory = self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let internal = self.device.push_error_scope(wgpu::ErrorFilter::Internal);
        GpuErrorScope {
            internal,
            out_of_memory,
            validation,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_opaque_compositing_when_the_surface_supports_it() {
        let supported = [
            wgpu::CompositeAlphaMode::PreMultiplied,
            wgpu::CompositeAlphaMode::Opaque,
        ];

        assert_eq!(
            surface_alpha_mode(&supported, false),
            wgpu::CompositeAlphaMode::Opaque
        );
        assert_eq!(
            surface_alpha_mode(&supported, true),
            wgpu::CompositeAlphaMode::PreMultiplied
        );
    }

    #[test]
    fn falls_back_to_auto_compositing_when_opaque_is_unavailable() {
        let alpha_mode = surface_alpha_mode(&[wgpu::CompositeAlphaMode::PreMultiplied], false);

        assert_eq!(alpha_mode, wgpu::CompositeAlphaMode::Auto);
    }

    #[test]
    fn prefers_linear_unorm_surface_for_srgb_encoded_terminal_colors() {
        let format = preferred_terminal_surface_format(&[
            wgpu::TextureFormat::Bgra8UnormSrgb,
            wgpu::TextureFormat::Bgra8Unorm,
        ]);

        assert_eq!(format, Some(wgpu::TextureFormat::Bgra8Unorm));
    }

    #[test]
    fn falls_back_to_srgb_surface_only_when_unorm_is_unavailable() {
        let format = preferred_terminal_surface_format(&[
            wgpu::TextureFormat::Rgba16Float,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        ]);

        assert_eq!(format, Some(wgpu::TextureFormat::Bgra8UnormSrgb));
    }

    fn software_adapter_info() -> wgpu::AdapterInfo {
        wgpu::AdapterInfo {
            name: "llvmpipe".into(),
            ..wgpu::AdapterInfo::new(wgpu::DeviceType::Cpu, wgpu::Backend::Gl)
        }
    }

    #[test]
    fn surface_without_standard_formats_is_renderer_unavailable_and_latched() {
        let _reset = SurfacePresentationLatchReset(());
        assert!(GpuContext::check_surface_presentation().is_ok());

        let error = presentable_surface_format(&[], &software_adapter_info())
            .expect_err("a surface with no formats can never present");

        assert!(matches!(
            error,
            NativeTerminalError::GpuSurfaceUnsupported(_)
        ));
        assert!(error
            .to_string()
            .contains("Surface does not support standard 8-bit RGBA/BGRA formats"));
        assert!(matches!(
            GpuContext::check_surface_presentation(),
            Err(NativeTerminalError::GpuSurfaceUnsupported(_))
        ));
    }

    #[test]
    fn surface_with_a_standard_format_does_not_latch() {
        let _reset = SurfacePresentationLatchReset(());
        let format = presentable_surface_format(
            &[wgpu::TextureFormat::Rgba8Unorm],
            &software_adapter_info(),
        )
        .unwrap();

        assert_eq!(format, wgpu::TextureFormat::Rgba8Unorm);
        assert!(GpuContext::check_surface_presentation().is_ok());
    }

    fn hw_adapter_info(name: &str) -> wgpu::AdapterInfo {
        wgpu::AdapterInfo {
            name: name.into(),
            ..wgpu::AdapterInfo::new(wgpu::DeviceType::DiscreteGpu, wgpu::Backend::Metal)
        }
    }

    #[test]
    fn recovery_policy_avoids_previous_gpu_for_alternate_hardware_before_cpu() {
        let infos = vec![
            hw_adapter_info("VendorX GPU"),
            hw_adapter_info("VendorY GPU"),
            software_adapter_info(),
        ];
        let policy = LaunchAdapterPolicy {
            avoid_adapter: Some("VendorX GPU".into()),
            force_recovery: true,
        };
        assert_eq!(select_adapter_index(&infos, &policy), Some(1));
    }

    #[test]
    fn recovery_policy_falls_back_to_cpu_when_no_alternate_hardware_exists() {
        let infos = vec![hw_adapter_info("VendorX GPU"), software_adapter_info()];
        let policy = LaunchAdapterPolicy {
            avoid_adapter: Some("vendorx gpu".into()),
            force_recovery: true,
        };
        assert_eq!(select_adapter_index(&infos, &policy), Some(1));
    }

    #[test]
    fn recovery_policy_reuses_only_adapter_as_last_resort() {
        let infos = vec![hw_adapter_info("VendorX GPU")];
        let policy = LaunchAdapterPolicy {
            avoid_adapter: Some("VendorX GPU".into()),
            force_recovery: true,
        };
        assert_eq!(select_adapter_index(&infos, &policy), Some(0));
    }
}
