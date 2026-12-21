//! What a screen reader hears of the art on the canvas: a node for each layer, and in it one for each object selected or
//! in sight, named as the Layers panel names it.

use egui::accesskit::{Rect as AccessRect, Role};
use lantern::behavior::CanvasView;
use lantern_vector_doc::{Node, NodeId};
use lantern_vector_geom::Rect;

use crate::LanternVectorApp;

/// The most objects described that are only in sight, so that a drawing of many thousand parts stays quick to read out;
/// every selected object is described.
const IN_SIGHT: usize = 300;

/// The most objects looked at for those in sight.
const LOOKED_AT: usize = 5_000;

/// The most selected objects described.
const SELECTED: usize = 1_000;

/// The node of `id` under the canvas `canvas`.
pub(crate) fn node_id(canvas: egui::Id, id: NodeId) -> egui::Id {
    canvas.with(("described art", id.0))
}

/// Writes the nodes of the active document's art under the canvas `canvas`, shown at `view`. Nothing while no screen
/// reader is on.
pub(super) fn show(app: &LanternVectorApp, ctx: &egui::Context, canvas: egui::Id, view: &CanvasView) {
    if ctx.with_accesskit_parents(|_| ()).is_none() {
        return;
    }
    let Some(st) = app.session.active() else { return };
    let lang = crate::i18n::current();
    // Names such as `<Rectangle>` lose the brackets, which a screen reader would read out.
    let name = |n: &Node| {
        let name = crate::panels::layers::shown_name(app, n, lang);
        name.strip_prefix('<').and_then(|s| s.strip_suffix('>')).map_or_else(|| name.clone(), str::to_owned)
    };
    let write = |n: &Node, parent: egui::Id, role: Role, selected: Option<bool>, at: Option<Rect>| {
        let (id, label) = (node_id(canvas, n.id), name(n));
        ctx.register_accesskit_parent(id, parent);
        ctx.accesskit_node_builder(id, |node| {
            node.set_role(role);
            node.set_label(label);
            if let Some(selected) = selected {
                node.set_selected(selected);
            }
            if let Some(at) = at {
                node.set_bounds(AccessRect { x0: at.x0, y0: at.y0, x1: at.x1, y1: at.y1 });
            }
        });
    };
    let room = view.rect;
    let room = Rect::new(f64::from(room.min.x), f64::from(room.min.y), f64::from(room.max.x), f64::from(room.max.y));
    let layers: Vec<(NodeId, Vec<NodeId>)> =
        st.doc.layers.iter().filter(|layer| layer.visible).map(|layer| (layer.id, layer.layer_art(true))).collect();
    // The layer that holds `id`, whether as its art or inside a group of it.
    let layer_of = |id: NodeId| st.doc.ancestry(id).and_then(|path| path.first().copied());
    for (layer, _) in &layers {
        if let Some(n) = st.doc.node(*layer) {
            write(n, canvas, Role::Group, None, None);
        }
    }
    for id in st.selection.objects.iter().take(SELECTED) {
        let Some(n) = st.doc.node(*id) else { continue };
        let parent = layer_of(*id).filter(|layer| layers.iter().any(|(l, _)| l == layer)).map_or(canvas, |layer| node_id(canvas, layer));
        write(n, parent, Role::GraphicsObject, Some(true), n.geometric_bounds().map(|b| on_screen(b, view)));
    }
    let selected: std::collections::HashSet<NodeId> = st.selection.objects.iter().copied().collect();
    let mut left = IN_SIGHT;
    for (layer, id) in layers.iter().flat_map(|(layer, art)| art.iter().map(move |id| (*layer, *id))).take(LOOKED_AT) {
        if left == 0 {
            break;
        }
        if selected.contains(&id) {
            continue;
        }
        let Some(n) = st.doc.node(id) else { continue };
        let Some(at) = n.geometric_bounds().map(|b| on_screen(b, view)) else { continue };
        if at.x0 <= room.x1 && at.x1 >= room.x0 && at.y0 <= room.y1 && at.y1 >= room.y0 {
            write(n, node_id(canvas, layer), Role::GraphicsObject, Some(false), Some(at));
            left -= 1;
        }
    }
}

/// The screen rectangle around `r`, in points: a rotated view turns `r`, so it holds all four corners.
fn on_screen(r: Rect, view: &CanvasView) -> Rect {
    let corners = [(r.x0, r.y0), (r.x1, r.y0), (r.x1, r.y1), (r.x0, r.y1)].map(|(x, y)| view.to_screen(lantern_vector_geom::Point::new(x, y)));
    let mut out = Rect::new(f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    for at in corners {
        out.x0 = out.x0.min(f64::from(at.x));
        out.y0 = out.y0.min(f64::from(at.y));
        out.x1 = out.x1.max(f64::from(at.x));
        out.y1 = out.y1.max(f64::from(at.y));
    }
    out
}
