//! Output rendering: window elements + chrome textures + cursor.

use smithay::{
    backend::renderer::{
        element::{
            surface::WaylandSurfaceRenderElement,
            AsRenderElements, Wrap,
        },
        gles::GlesRenderer,
        Color32F, ImportAll, ImportMem,
    },
    desktop::space::{space_render_elements, SurfaceTree, SpaceRenderElements},
    input::pointer::CursorImageStatus,
    output::Output,
    render_elements,
    utils::Scale,
    utils::IsAlive as _,
};

use crate::element::{WindowElement, WindowRenderElement};

render_elements! {
    pub CustomRenderElements<R> where
        R: ImportAll + ImportMem;
    Surface=WaylandSurfaceRenderElement<R>,
}

render_elements! {
    pub OutputRenderElements<R, E> where R: ImportAll + ImportMem;
    Space=SpaceRenderElements<R, E>,
    Window=Wrap<E>,
    Chrome=smithay::backend::renderer::element::texture::TextureRenderElement<R::TextureId>,
    Custom=CustomRenderElements<R>,
}

pub const CLEAR_COLOR: Color32F = Color32F::new(0.07, 0.07, 0.08, 1.0);

/// Gather all elements for one output frame: chrome below windows, then
/// windows, then overlays on top (cursors are pushed in front by the
/// backend loop). The damage tracker expects elements FRONT-TO-BACK and
/// culls what an opaque element covers, so the fullscreen wallpaper goes
/// strictly LAST.
pub fn gather_elements(
    output: &Output,
    space: &smithay::desktop::Space<WindowElement>,
    fullscreen: &Option<WindowElement>,
    chrome: Option<&crate::chrome::ChromeFrame>,
    renderer: &mut GlesRenderer,
) -> Vec<OutputRenderElements<GlesRenderer, WindowRenderElement>> {
    let scale = Scale::from(output.current_scale().fractional_scale());

    let mut elements: Vec<OutputRenderElements<GlesRenderer, WindowRenderElement>> = Vec::new();

    if let Some(chrome) = chrome {
        for el in crate::chrome::chrome_overlays(chrome) {
            elements.push(OutputRenderElements::Chrome(el));
        }
    }

    if let Some(fullscreen) = fullscreen {
        if fullscreen.alive() {
            let window_elements: Vec<WindowRenderElement> =
                AsRenderElements::<GlesRenderer>::render_elements(
                    fullscreen,
                    renderer,
                    (0, 0).into(),
                    scale,
                    1.0,
                );
            elements.extend(window_elements.into_iter().map(|e| OutputRenderElements::Window(Wrap::from(e))));
            return elements;
        }
    }

    let space_elements = space_render_elements::<_, WindowElement, _>(renderer, [space], output, 1.0)
        .expect("output without mode");
    elements.extend(space_elements.into_iter().map(OutputRenderElements::Space));

    // Bar and dock below the windows, wallpaper at the very bottom.
    if let Some(chrome) = chrome {
        for el in crate::chrome::chrome_elements_below(chrome) {
            elements.push(OutputRenderElements::Chrome(el));
        }
    }

    elements
}

/// Cursor render element (nested: draw the client-set cursor surface).
/// Granular borrows: the mutable cursor status, the pointer location and
/// the renderer are passed separately so this runs inside bind().
pub fn cursor_elements(
    cursor_status: &mut CursorImageStatus,
    pointer_location: smithay::utils::Point<f64, smithay::utils::Logical>,
    renderer: &mut GlesRenderer,
    scale: Scale<f64>,
) -> Vec<CustomRenderElements<GlesRenderer>> {
    let mut reset = false;
    if let CursorImageStatus::Surface(ref surface) = *cursor_status {
        reset = !surface.alive();
    }
    if reset {
        *cursor_status = CursorImageStatus::default_named();
    }

    let mut elements = Vec::new();
    if let CursorImageStatus::Surface(ref surface) = *cursor_status {
        let hotspot = smithay::wayland::compositor::with_states(surface, |states| {
            states
                .data_map
                .get::<std::sync::Mutex<smithay::input::pointer::CursorImageAttributes>>()
                .map(|m| m.lock().unwrap().hotspot)
                .unwrap_or_default()
        });
        let pos = (pointer_location - hotspot.to_f64())
            .to_physical(scale)
            .to_i32_round();
        elements.extend(
            AsRenderElements::<GlesRenderer>::render_elements(
                &SurfaceTree::from_surface(surface),
                renderer,
                pos,
                scale,
                1.0,
            ),
        );
    }
    elements
}
