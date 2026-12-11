// The diagrams' pan and zoom: the steps the buttons take, the zoom that fits it all, and the scroll offsets that keep
// the point under the pointer still or bring a box to the middle. GPUI can't scale a subtree, so Zoomed lays its child
// out at a larger or smaller rem instead. Every size in a diagram is in rems, text and icons too.
use std::panic::Location;

use gpui_kit::component::button::Button;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::{Disableable, Icon, IconName, Sizable, h_flex};
use gpui_kit::*;

use crate::form;
use crate::i18n::t;
use crate::tokens::TEXT_XS;

pub const MIN: f32 = 0.1;
pub const MAX: f32 = 2.;
// It opens at least this large, so names stay readable. Fit goes further.
pub const READABLE: f32 = 0.5;
const STEPS: [f32; 14] = [0.1, 0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1., 1.1, 1.25, 1.5, 1.75, 2.];
// A wheel or trackpad scroll this far doubles or halves the zoom.
const WHEEL_DOUBLING: f32 = 240.;
// A press that moves further pans, and doesn't count as a click.
const PAN_SLOP: Pixels = px(4.);
// Unzoomed room round the content, for the bars that lie over the view's edges.
pub const PAD: Pixels = Scrollbar::width();

// What a pan drags, tagged with its canvas since every canvas hears it; GPUI draws it, so it draws nothing.
#[derive(Clone, Copy, PartialEq)]
pub struct Pan(EntityId, &'static str);

impl Render for Pan {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

// The zoom and scroll over content `size` rems across, which is centred while smaller than the view.
pub struct Viewport {
    pub zoom: f32,
    pub scroll: ScrollHandle,
    size: Size<f32>,
    fitted: bool,
    // Where the pointer and the scroll were when a press started, and whether it moved far enough to be a pan.
    pan: Option<(Point<Pixels>, Point<Pixels>)>,
    pub panned: bool,
}

impl Viewport {
    pub fn new(width: f32, height: f32) -> Self {
        let size = size(width, height);
        Self { zoom: 1., scroll: ScrollHandle::new(), size, fitted: false, pan: None, panned: false }
    }

    // New content, fitted again on the next frame when `refit`.
    pub fn resize(&mut self, width: f32, height: f32, refit: bool) {
        self.size = size(width, height);
        self.fitted &= !refit;
    }

    #[cfg(feature = "snapshot")]
    pub fn fitted(&self) -> bool {
        self.fitted
    }

    pub fn content(&self, rem: Pixels, zoom: f32) -> Size<Pixels> {
        size(rem * self.size.width * zoom, rem * self.size.height * zoom)
    }

    // The empty room around the content, PAD at least.
    pub fn margin(&self, rem: Pixels, zoom: f32) -> Point<Pixels> {
        let (view, content) = (self.scroll.bounds().size, self.content(rem, zoom));
        point(((view.width - content.width) / 2.).max(PAD), ((view.height - content.height) / 2.).max(PAD))
    }

    // The view less its PADs, which Fit fills.
    pub fn room(&self) -> Size<Pixels> {
        let view = self.scroll.bounds().size;
        size(view.width - PAD * 2., view.height - PAD * 2.)
    }

    // Opens with all of it in view, unless that would make it too small to read.
    pub fn fit_once(&mut self, window: &Window) {
        if self.fitted {
            return;
        }
        let view = self.scroll.bounds().size;
        if view.width > px(0.) && view.height > px(0.) {
            self.zoom = fit(self.content(window.rem_size(), 1.), self.room()).clamp(READABLE, 1.);
            self.fitted = true;
        } else {
            window.request_animation_frame();
        }
    }

    pub fn fit(&mut self, rem: Pixels) {
        self.zoom = fit(self.content(rem, 1.), self.room());
        self.scroll.set_offset(point(px(0.), px(0.)));
    }

    // Keeps `anchor`, or else the view's middle, over the same content; false if unchanged.
    pub fn zoom_to(&mut self, zoom: f32, anchor: Option<Point<Pixels>>, rem: Pixels) -> bool {
        let zoom = zoom.clamp(MIN, MAX);
        if (zoom - self.zoom).abs() < 1e-4 {
            return false;
        }
        let view = self.scroll.bounds();
        let anchor = anchor.map_or(point(view.size.width / 2., view.size.height / 2.), |at| at - view.origin);
        let from = self.scroll.offset() + self.margin(rem, self.zoom);
        let offset = anchored(from, anchor, self.zoom, zoom) - self.margin(rem, zoom);
        self.zoom = zoom;
        self.scroll.set_offset(offset);
        true
    }

    // Scrolls the content's point `(x, y)`, in rems, to the middle of the view.
    pub fn centre_on(&mut self, (x, y): (f32, f32), rem: Pixels) {
        let (scale, margin, content) = (rem * self.zoom, self.margin(rem, self.zoom), self.content(rem, self.zoom));
        let target = margin + point(scale * x, scale * y);
        let whole = size(content.width + margin.x * 2., content.height + margin.y * 2.);
        self.scroll.set_offset(centred(target, self.scroll.bounds().size, whole));
    }

    // The content in view, in rems, `spare` views wider each way; None until the view is laid out. The offset is
    // clamped as GPUI's prepaint will.
    pub fn visible(&self, rem: Pixels, spare: f32) -> Option<Rect> {
        let view = self.scroll.bounds().size;
        if view.width <= px(0.) || view.height <= px(0.) {
            return None;
        }
        let (margin, content, offset) =
            (self.margin(rem, self.zoom), self.content(rem, self.zoom), self.scroll.offset());
        let start = |offset: Pixels, view: Pixels, content: Pixels, margin: Pixels| {
            -offset.clamp((view - content - margin * 2.).min(px(0.)), px(0.)) - margin
        };
        let scale = rem * self.zoom;
        let (left, top) = (
            start(offset.x, view.width, content.width, margin.x) / scale,
            start(offset.y, view.height, content.height, margin.y) / scale,
        );
        let (width, height) = (view.width / scale, view.height / scale);
        Some(Rect {
            left: left - width * spare,
            top: top - height * spare,
            right: left + width * (1. + spare),
            bottom: top + height * (1. + spare),
        })
    }

    // Where the content's point `(x, y)`, in rems, is in the window.
    pub fn in_window(&self, (x, y): (f32, f32), rem: Pixels) -> Point<Pixels> {
        let scale = rem * self.zoom;
        self.scroll.bounds().origin + self.scroll.offset() + self.margin(rem, self.zoom) + point(scale * x, scale * y)
    }

    fn press(&mut self, at: Point<Pixels>) {
        self.pan = Some((at, self.scroll.offset()));
        self.panned = false;
    }

    fn drag(&mut self, at: Point<Pixels>) -> bool {
        let Some((start, offset)) = self.pan else { return false };
        let moved = at - start;
        self.panned |= moved.x.abs().max(moved.y.abs()) > PAN_SLOP;
        self.scroll.set_offset(offset + moved);
        true
    }
}

// A part of the content, in rems from its corner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Rect {
    pub const ALL: Rect = Rect { left: f32::MIN, top: f32::MIN, right: f32::MAX, bottom: f32::MAX };

    pub fn meets(&self, other: &Rect) -> bool {
        self.left <= other.right && other.left <= self.right && self.top <= other.bottom && other.top <= self.bottom
    }

    pub fn holds(&self, other: &Rect) -> bool {
        self.left <= other.left && self.top <= other.top && other.right <= self.right && other.bottom <= self.bottom
    }

    // What of the content `bounds` shows through the window's content mask.
    pub fn shown(bounds: Bounds<Pixels>, window: &Window) -> Rect {
        let (mask, rem) = (window.content_mask().bounds, window.rem_size());
        let at = |by: Pixels, from: Pixels| (by - from) / rem;
        Rect {
            left: at(mask.left(), bounds.left()),
            top: at(mask.top(), bounds.top()),
            right: at(mask.right(), bounds.left()),
            bottom: at(mask.bottom(), bounds.top()),
        }
    }
}

// Laid in the content: asks for a frame when what shows strays past what the last render built.
pub fn culled(built: Rect) -> impl IntoElement {
    gpui_kit::canvas(
        move |bounds, window, _| {
            if !built.holds(&Rect::shown(bounds, window)) {
                window.request_animation_frame();
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

// The scrolling area, where a drag pans and a pinch zooms about the pointer.
pub fn area<V: 'static>(
    id: &'static str,
    viewport: &Viewport,
    get: fn(&mut V) -> &mut Viewport,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let owner = cx.entity_id();
    div()
        .id(id)
        .size_full()
        .flex()
        .overflow_scroll()
        .track_scroll(&viewport.scroll)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, _| get(this).press(event.position)),
        )
        .on_drag(Pan(owner, id), |pan, _, _, cx| cx.new(|_| *pan))
        .on_drag_move(cx.listener(move |this, event: &DragMoveEvent<Pan>, _, cx| {
            if *event.drag(cx) == Pan(owner, id) && get(this).drag(event.event.position) {
                cx.notify();
            }
        }))
        .on_pinch(cx.listener(move |this, event: &PinchEvent, window, cx| {
            let viewport = get(this);
            if viewport.zoom_to(viewport.zoom * (1. + event.delta), Some(event.position), window.rem_size()) {
                cx.notify();
            }
        }))
}

// Laid over the area: ⌘ or Ctrl with the wheel zooms about the pointer instead of scrolling.
pub fn wheel_zoom<V: 'static>(get: fn(&mut V) -> &mut Viewport, cx: &mut Context<V>) -> impl IntoElement + use<V> {
    let this = cx.entity().downgrade();
    gpui_kit::canvas(
        // Menus and dialogs over the canvas occlude it.
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            let this = this.clone();
            window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                let zooming = event.modifiers.platform || event.modifiers.control;
                if phase != DispatchPhase::Capture || !zooming || !hitbox.should_handle_scroll(window) {
                    return;
                }
                cx.stop_propagation();
                let dy = event.delta.pixel_delta(window.line_height()).y;
                let _ = this.update(cx, |view, cx| {
                    let viewport = get(view);
                    if viewport.zoom_to(wheel(viewport.zoom, dy), Some(event.position), window.rem_size()) {
                        cx.notify();
                    }
                });
            });
        },
    )
    .absolute()
    .inset_0()
}

// A canvas' layers: dots, `area` and the wheel zoom; callers size it, add overlays, then the scrollbar.
pub fn canvas<V: 'static>(
    viewport: &Viewport,
    get: fn(&mut V) -> &mut Viewport,
    dot: Hsla,
    area: impl IntoElement,
    cx: &mut Context<V>,
) -> Div {
    let (scroll, zoom) = (viewport.scroll.clone(), viewport.zoom);
    let dots = gpui_kit::canvas(
        |_, _, _| {},
        move |bounds, _, window, _| crate::er_diagram::paint_dots(bounds, scroll.offset(), zoom, dot, window),
    )
    .absolute()
    .inset_0();
    div().relative().child(dots).child(area).child(wheel_zoom(get, cx))
}

// The next step in or out from `zoom`, which may sit between steps after a pinch.
pub fn step(zoom: f32, inward: bool) -> f32 {
    match inward {
        true => STEPS.iter().copied().find(|s| *s > zoom + 0.005).unwrap_or(MAX),
        false => STEPS.iter().rev().copied().find(|s| *s < zoom - 0.005).unwrap_or(MIN),
    }
}

// The zoom that shows all of `content`, as laid out at 100%, in `viewport`. Never above 100%.
pub fn fit(content: Size<Pixels>, viewport: Size<Pixels>) -> f32 {
    let x = viewport.width / content.width.max(px(1.));
    let y = viewport.height / content.height.max(px(1.));
    x.min(y).clamp(MIN, 1.)
}

// The zoom a wheel scroll of `dy` gives, up for in.
pub fn wheel(zoom: f32, dy: Pixels) -> f32 {
    (zoom * 2f32.powf(dy.as_f32() / WHEEL_DOUBLING)).clamp(MIN, MAX)
}

// The scroll offset that keeps the content under `anchor`, a point in the viewport, where it is while the zoom goes
// from `from` to `to`. GPUI offsets are negative as content scrolls up and left.
pub fn anchored(offset: Point<Pixels>, anchor: Point<Pixels>, from: f32, to: f32) -> Point<Pixels> {
    let ratio = to / from;
    point(anchor.x - (anchor.x - offset.x) * ratio, anchor.y - (anchor.y - offset.y) * ratio)
}

// The scroll offset that puts `target`, a point of the content, in the middle of the viewport, as far as the content
// scrolls.
pub fn centred(target: Point<Pixels>, viewport: Size<Pixels>, content: Size<Pixels>) -> Point<Pixels> {
    let axis = |target: Pixels, view: Pixels, size: Pixels| {
        let lowest = (view - size).min(px(0.));
        (view / 2. - target).max(lowest).min(px(0.))
    };
    point(axis(target.x, viewport.width, content.width), axis(target.y, viewport.height, content.height))
}

// Zoom out, reset and in; the reset keeps one width so nothing shifts.
pub fn buttons<V: 'static>(
    id: &'static str,
    viewport: &Viewport,
    enabled: bool,
    get: fn(&mut V) -> &mut Viewport,
    cx: &mut Context<V>,
) -> impl IntoElement + use<V> {
    let zoom = viewport.zoom;
    let set = move |this: &mut V, to: f32, window: &mut Window, cx: &mut Context<V>| {
        if get(this).zoom_to(to, None, window.rem_size()) {
            cx.notify();
        }
    };
    let name = move |part: &str| format!("{id}-zoom-{part}");
    h_flex()
        .child(
            form::filter_button(ElementId::Name(name("out").into()), Icon::new(IconName::Minus))
                .debug_selector(move || name("out"))
                .rounded_tr(px(0.))
                .rounded_br(px(0.))
                .disabled(!enabled || zoom <= MIN)
                .tooltip(t(cx, "erDiagram.zoomOut"))
                .on_click(cx.listener(move |this, _, window, cx| set(this, step(zoom, false), window, cx))),
        )
        .child(
            Button::new(ElementId::Name(name("reset").into()))
                .debug_selector(move || name("reset"))
                .small()
                .h(rems(form::FIELD_REM))
                .w(rems(3.692))
                .p_0()
                .rounded(px(0.))
                .border_l_0()
                .child(div().text_size(TEXT_XS).child(format!("{}%", (zoom * 100.).round())))
                .disabled(!enabled)
                .tooltip(t(cx, "erDiagram.zoomReset"))
                .on_click(cx.listener(move |this, _, window, cx| set(this, 1., window, cx))),
        )
        .child(
            form::filter_button(ElementId::Name(name("in").into()), Icon::new(IconName::Plus))
                .debug_selector(move || name("in"))
                .rounded_tl(px(0.))
                .rounded_bl(px(0.))
                .border_l_0()
                .disabled(!enabled || zoom >= MAX)
                .tooltip(t(cx, "erDiagram.zoomIn"))
                .on_click(cx.listener(move |this, _, window, cx| set(this, step(zoom, true), window, cx))),
        )
}

// At least the view's size, centring smaller content; Taffy shares overflow with auto margins, hiding the top.
pub fn stage(content: impl IntoElement) -> Div {
    let stage = div().flex_none().self_start().min_w_full().min_h_full().p(PAD);
    stage.flex().items_center().justify_center().child(content)
}

pub struct Zoomed {
    zoom: f32,
    rem: Pixels,
    child: AnyElement,
}

pub fn zoomed(zoom: f32, child: impl IntoElement) -> Zoomed {
    Zoomed { zoom, rem: px(0.), child: child.into_any_element() }
}

impl Element for Zoomed {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    // The child's own layout, at the zoomed rem.
    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        self.rem = window.rem_size() * self.zoom;
        let rem = self.rem;
        (window.with_rem_size(Some(rem), |window| self.child.request_layout(window, cx)), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let rem = self.rem;
        window.with_rem_size(Some(rem), |window| self.child.prepaint(window, cx));
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let rem = self.rem;
        window.with_rem_size(Some(rem), |window| self.child.paint(window, cx));
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{point, px, size};

    use super::{MAX, MIN, anchored, centred, fit, step, wheel};

    #[test]
    fn steps_walk_the_ladder_from_anywhere() {
        assert_eq!((step(1., true), step(1., false)), (1.1, 0.9));
        assert_eq!((step(0.6, true), step(0.6, false)), (0.67, 0.5), "after a pinch");
        assert_eq!((step(MAX, true), step(MIN, false)), (MAX, MIN));
    }

    #[test]
    fn fit_never_goes_past_full_size() {
        assert_eq!(fit(size(px(400.), px(300.)), size(px(800.), px(600.))), 1.);
        assert_eq!(fit(size(px(2000.), px(500.)), size(px(1000.), px(500.))), 0.5);
        assert_eq!(fit(size(px(100_000.), px(10.)), size(px(1000.), px(500.))), MIN);
    }

    #[test]
    fn the_wheel_zooms_in_going_up_and_stays_in_range() {
        assert!(wheel(1., px(120.)) > 1. && wheel(1., px(-120.)) < 1.);
        assert!((wheel(1., px(240.)) - 2.).abs() < 1e-5);
        assert_eq!(wheel(1.9, px(1000.)), MAX);
    }

    #[test]
    fn anchoring_keeps_the_point_under_the_pointer() {
        let (offset, anchor) = (point(px(-100.), px(-40.)), point(px(300.), px(200.)));
        let content = |offset: gpui_kit::Point<gpui_kit::Pixels>, zoom: f32| {
            point((anchor.x - offset.x) / zoom, (anchor.y - offset.y) / zoom)
        };
        let moved = anchored(offset, anchor, 1., 1.5);
        let (before, after) = (content(offset, 1.), content(moved, 1.5));
        assert!((before.x - after.x).abs() < px(0.01) && (before.y - after.y).abs() < px(0.01));
    }

    #[test]
    fn centring_stays_within_the_scroll_range() {
        let (viewport, content) = (size(px(800.), px(600.)), size(px(3000.), px(400.)));
        assert_eq!(centred(point(px(1500.), px(200.)), viewport, content), point(px(-1100.), px(0.)));
        assert_eq!(centred(point(px(2950.), px(200.)), viewport, content).x, px(-2200.), "the end");
        assert_eq!(centred(point(px(10.), px(200.)), viewport, content).x, px(0.), "the start");
    }
}
