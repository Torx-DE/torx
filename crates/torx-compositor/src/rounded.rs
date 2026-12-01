//! Rounded window corners: `RoundedSurfaceElement` draws a window's main
//! surface through `render/shaders/rounded_corners.frag`, which multiplies
//! the content by a rounded-rect coverage. The titlebar is a separate
//! texture with rounded top corners; CSD windows are left alone.

use smithay::backend::renderer::{
    element::{
        surface::{WaylandSurfaceRenderElement, WaylandSurfaceTexture},
        Element, Id, Kind, RenderElement,
    },
    gles::{GlesError, GlesFrame, GlesRenderer, GlesTexProgram, Uniform, UniformName, UniformType},
    utils::{CommitCounter, DamageSet, OpaqueRegions},
};
use smithay::utils::{Buffer as BufferCoords, Physical, Rectangle, Scale, Transform};

const SHADER: &str = include_str!("render/shaders/rounded_corners.frag");

/// Default corner radius of Torx windows, in logical pixels. The live
/// value comes from `effects.window_radius` in the config; call
/// [`set_window_radius`] at startup and on config reload.
pub const WINDOW_RADIUS: f32 = 12.0;

static RADIUS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(WINDOW_RADIUS as u32);

/// The configured window corner radius (logical px).
pub fn window_radius() -> f32 {
    RADIUS.load(std::sync::atomic::Ordering::Relaxed) as f32
}

/// Set the configured window corner radius (logical px, 0..=28).
pub fn set_window_radius(px: u32) {
    RADIUS.store(px.min(28), std::sync::atomic::Ordering::Relaxed);
}

/// Cached per EGL context; `None` records a failed compile so we log once.
struct ProgramSlot(Option<GlesTexProgram>);

pub fn program(renderer: &mut GlesRenderer) -> Option<GlesTexProgram> {
    if let Some(slot) = renderer.egl_context().user_data().get::<ProgramSlot>() {
        return slot.0.clone();
    }
    let compiled = renderer
        .compile_custom_texture_shader(
            SHADER,
            &[
                UniformName::new("size", UniformType::_2f),
                UniformName::new("radii", UniformType::_4f),
                UniformName::new("y_inv", UniformType::_1f),
            ],
        )
        .map_err(|err| {
            tracing::error!("rounded-corner shader failed to compile: {err} (windows stay square)");
        })
        .ok();
    renderer
        .egl_context()
        .user_data()
        .insert_if_missing(|| ProgramSlot(compiled.clone()));
    compiled
}

#[derive(Debug)]
pub struct RoundedSurfaceElement {
    inner: WaylandSurfaceRenderElement<GlesRenderer>,
    /// top-left, top-right, bottom-right, bottom-left, logical px
    radii: [f32; 4],
    scale: f64,
    program: GlesTexProgram,
}

impl RoundedSurfaceElement {
    pub fn new(
        inner: WaylandSurfaceRenderElement<GlesRenderer>,
        radii: [f32; 4],
        scale: f64,
        program: GlesTexProgram,
    ) -> Self {
        Self { inner, radii, scale, program }
    }
}

impl Element for RoundedSurfaceElement {
    fn id(&self) -> &Id {
        self.inner.id()
    }
    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }
    fn location(&self, scale: Scale<f64>) -> smithay::utils::Point<i32, Physical> {
        self.inner.location(scale)
    }
    fn src(&self) -> Rectangle<f64, BufferCoords> {
        self.inner.src()
    }
    fn transform(&self) -> Transform {
        self.inner.transform()
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }
    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }
    // The corners are transparent: never claim opaque pixels, or the
    // damage tracker would cull what is visible behind them.
    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }
    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }
    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl RenderElement<GlesRenderer> for RoundedSurfaceElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        let s = self.scale as f32;
        let y_inverted = match self.inner.texture() {
            WaylandSurfaceTexture::Texture(t) => t.is_y_inverted(),
            _ => false,
        };
        frame.override_default_tex_program(
            self.program.clone(),
            vec![
                Uniform::new("size", (dst.size.w as f32, dst.size.h as f32)),
                Uniform::new(
                    "radii",
                    [self.radii[0] * s, self.radii[1] * s, self.radii[2] * s, self.radii[3] * s],
                ),
                Uniform::new("y_inv", if y_inverted { 1.0f32 } else { 0.0f32 }),
            ],
        );
        let result =
            RenderElement::<GlesRenderer>::draw(&self.inner, frame, src, dst, damage, opaque_regions);
        frame.clear_tex_program_override();
        result
    }
}
