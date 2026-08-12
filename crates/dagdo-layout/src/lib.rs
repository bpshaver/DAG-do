//! Geometry for the graph view: a [`TaskGraph`] in, positioned boxes and edge
//! polylines out.
//!
//! The mapping this crate performs is the heart of the rendering model, and it
//! is deliberately asymmetric between the two edge kinds:
//!
//! - **`SubtaskOf` becomes containment**, via dagre's `set_parent`. It is *not*
//!   an edge and nothing is drawn between child and parent — the nested box is
//!   the visual. Because containment is a forest, nesting is unambiguous at any
//!   depth.
//! - **`Blocks` becomes an edge**, and is the only thing that turns into an
//!   arrow.
//!
//! Kept free of I/O and of any UI framework so the same geometry serves the
//! desktop and web renderers, and so it survives a change of UI toolkit.
//!
//! ## Layout stability
//!
//! dagre breaks ties by node insertion order, so nodes are fed in
//! [`TaskGraph::tasks`] order — which is creation order, not id order. Ordering
//! by the random bytes of a v4 UUID would reshuffle the whole diagram every time
//! a task was added.

mod text;

pub use text::{text_width, wrap};

use std::collections::{HashMap, HashSet};

use dagdo_model::{EdgeKind, TaskGraph, TaskId};
use dagre::graph::{Graph, GraphOptions};
use dagre::{EdgeLabel, NodeLabel, RankDir, layout as dagre_layout};

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// An axis-aligned box. Stored as top-left plus size, unlike dagre's
/// centre-based convention, because that is what SVG and hit-testing want.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn right(&self) -> f64 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }
    pub fn centre(&self) -> Point {
        Point {
            x: self.x + self.w / 2.0,
            y: self.y + self.h / 2.0,
        }
    }
    pub fn contains_point(&self, p: Point) -> bool {
        p.x >= self.x && p.x <= self.right() && p.y >= self.y && p.y <= self.bottom()
    }
    /// Whether the two boxes overlap at all. Used by marquee selection, which
    /// should catch a box the rubber band merely clips rather than demanding it
    /// be fully enclosed.
    pub fn intersects(&self, other: &Rect) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    /// Normalised box between two arbitrary corners, so a marquee dragged up or
    /// to the left still has positive width and height.
    pub fn between(a: Point, b: Point) -> Rect {
        Rect {
            x: a.x.min(b.x),
            y: a.y.min(b.y),
            w: (a.x - b.x).abs(),
            h: (a.y - b.y).abs(),
        }
    }

    pub fn contains_rect(&self, inner: &Rect) -> bool {
        const EPS: f64 = 0.01;
        self.x - EPS <= inner.x
            && self.right() + EPS >= inner.right()
            && self.y - EPS <= inner.y
            && self.bottom() + EPS >= inner.bottom()
    }
}

/// Which way dependencies run.
///
/// A chain costs one rank per step, so its length grows along this axis and
/// nothing wraps. Since a task box is far wider than it is tall, a long chain
/// is much more compact running downward than across.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Flow {
    #[default]
    LeftToRight,
    TopToBottom,
}

impl Flow {
    fn rankdir(self) -> RankDir {
        match self {
            Flow::LeftToRight => RankDir::LR,
            Flow::TopToBottom => RankDir::TB,
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Flow::LeftToRight => Flow::TopToBottom,
            Flow::TopToBottom => Flow::LeftToRight,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Flow::LeftToRight => "flow: →",
            Flow::TopToBottom => "flow: ↓",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Narrowest a box may be, so a one-word task is not a sliver.
    pub min_node_width: f64,
    /// Widest, before the label wraps instead of stretching further.
    pub max_node_width: f64,
    /// Horizontal room the label does not get: the completion circle on the
    /// left and breathing space on the right.
    pub node_padding_x: f64,
    pub node_min_height: f64,
    /// Vertical room around the label.
    pub node_padding_y: f64,
    /// Lines before the label is ellipsised. Boxes that grow without limit
    /// wreck the layout.
    pub max_lines: usize,
    /// Label size at the top level; nested boxes step down from here.
    pub font_size: f64,
    pub font_step: f64,
    pub min_font_size: f64,
    pub line_spacing: f64,
    /// Size of the marker drawn at a box's right edge.
    pub badge_font_size: f64,
    /// Markers to be drawn, by task. A badged box is widened to hold both its
    /// label and its marker — without this the label runs underneath it, since
    /// the box is otherwise sized from the text alone.
    pub badges: HashMap<TaskId, String>,
    /// Breathing room between a cluster's border and its children.
    pub cluster_padding: f64,
    pub nodesep: f64,
    pub ranksep: f64,
    pub flow: Flow,
    /// Tasks drawn as a single closed box, with their subtasks hidden and any
    /// `Blocks` edges touching those subtasks re-routed onto the box.
    pub collapsed: HashSet<TaskId>,
    /// Tasks omitted from the diagram entirely, along with every edge touching
    /// them. Unlike `collapsed`, nothing stands in for them — used for filters
    /// such as "hide completed".
    pub hidden: HashSet<TaskId>,
}

impl Options {
    /// Label size for a box at `depth`. Nested boxes read smaller.
    pub fn font_at(&self, depth: usize) -> f64 {
        (self.font_size - depth as f64 * self.font_step).max(self.min_font_size)
    }

    pub fn line_height(&self, font_size: f64) -> f64 {
        font_size * self.line_spacing
    }

    /// Room a marker needs at the right edge, including a gap before it.
    pub fn badge_room(&self, badge: Option<&str>) -> f64 {
        match badge.filter(|b| !b.is_empty()) {
            Some(badge) => text::text_width(badge, self.badge_font_size) + 10.0,
            None => 0.0,
        }
    }

    /// How big a leaf box has to be to hold `title`, and its marker if it has
    /// one.
    ///
    /// Returns the finished lines alongside the size so the renderer draws
    /// exactly what was measured.
    pub fn measure(&self, title: &str, depth: usize, badge: Option<&str>) -> (Vec<String>, f64, f64) {
        let font = self.font_at(depth);
        let reserved = self.node_padding_x + self.badge_room(badge);
        let available = (self.max_node_width - reserved).max(40.0);
        let lines = text::wrap(title, font, available, self.max_lines);

        let widest = lines
            .iter()
            .map(|line| text::text_width(line, font))
            .fold(0.0_f64, f64::max);

        let width = (widest + reserved).clamp(self.min_node_width, self.max_node_width);
        let height = (lines.len() as f64 * self.line_height(font) + self.node_padding_y * 2.0)
            .max(self.node_min_height);

        (lines, width, height)
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            min_node_width: 104.0,
            max_node_width: 260.0,
            node_padding_x: 40.0,
            node_min_height: 40.0,
            node_padding_y: 13.0,
            max_lines: 3,
            font_size: 13.5,
            font_step: 1.2,
            min_font_size: 10.5,
            line_spacing: 1.35,
            badge_font_size: 11.0,
            badges: HashMap::new(),
            cluster_padding: 24.0,
            // Dependencies read left-to-right, so rank separation is horizontal
            // and wants more room than the within-rank gap.
            nodesep: 40.0,
            ranksep: 80.0,
            flow: Flow::default(),
            collapsed: HashSet::new(),
            hidden: HashSet::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PositionedNode {
    pub id: TaskId,
    pub rect: Rect,
    /// Nesting depth among *visible* nodes: 0 for a top-level box. Drives the
    /// "children render smaller" treatment.
    pub depth: usize,
    /// True when this box encloses visible children, so it should be drawn as a
    /// container rather than as a task card.
    pub is_cluster: bool,
    /// True when this box has subtasks that are currently hidden.
    pub is_collapsed: bool,
    pub parent: Option<TaskId>,
    /// The label as it should be drawn, already wrapped. Sizing used exactly
    /// these lines, so re-splitting the title at render time would risk text
    /// that no longer fits its box.
    pub lines: Vec<String>,
    pub font_size: f64,
    /// Marker for the right edge. The box was widened to hold it, so drawing
    /// anything else here risks the overlap this exists to prevent.
    pub badge: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EdgePath {
    /// Endpoints after collapse re-routing — these are the boxes actually drawn,
    /// which may be ancestors of the tasks the underlying edge connects.
    pub from: TaskId,
    pub to: TaskId,
    pub points: Vec<Point>,
    /// The real `Blocks` edges this arrow stands for, as (blocker, blocked).
    ///
    /// Usually one. Collapsing merges several onto the same pair of boxes, and
    /// `from`/`to` above are then the boxes rather than the tasks — so anything
    /// acting on an arrow, deletion especially, has to work from this rather
    /// than from the drawn endpoints.
    pub sources: Vec<(TaskId, TaskId)>,
}

impl EdgePath {
    /// How many dependencies this one arrow represents.
    pub fn merged(&self) -> usize {
        self.sources.len()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Layout {
    /// Parents before children, so a renderer drawing in order gets correct
    /// stacking without sorting.
    pub nodes: Vec<PositionedNode>,
    pub edges: Vec<EdgePath>,
    pub bounds: Rect,
}

impl Layout {
    pub fn node(&self, id: TaskId) -> Option<&PositionedNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Topmost box containing `p`, searched child-first so the innermost visible
    /// box wins — which is what a click should select.
    pub fn hit(&self, p: Point) -> Option<&PositionedNode> {
        self.nodes.iter().rev().find(|n| n.rect.contains_point(p))
    }
}

/// Lay out a task graph.
pub fn layout(graph: &TaskGraph, opts: &Options) -> Layout {
    let vis = Visibility::new(graph, &opts.collapsed, &opts.hidden);

    let mut dg: Graph<NodeLabel, EdgeLabel> = Graph::with_options(GraphOptions {
        directed: true,
        multigraph: true,
        compound: true,
    });

    // Nodes, in creation order — see the layout-stability note above.
    //
    // Measurements are kept: dagre is handed the size, and the renderer is
    // handed the same lines that produced it.
    let mut measured: HashMap<TaskId, (Vec<String>, f64)> = HashMap::new();

    for task in graph.tasks() {
        if !vis.is_visible(task.id) {
            continue;
        }
        let is_cluster = vis.is_cluster(task.id);
        let depth = vis.depth(task.id);
        let badge = opts.badges.get(&task.id).filter(|b| !b.is_empty());
        let (lines, width, height) = opts.measure(&task.title, depth, badge.map(|b| b.as_str()));
        measured.insert(task.id, (lines, opts.font_at(depth)));

        dg.set_node(
            key(task.id),
            Some(NodeLabel {
                // A cluster is sized by dagre from its contents; seeding
                // width/height would only fight it. Its label is fitted to
                // whatever width that produces, at render time.
                width: if is_cluster { 0.0 } else { width },
                height: if is_cluster { 0.0 } else { height },
                padding: if is_cluster { opts.cluster_padding } else { 0.0 },
                ..NodeLabel::default()
            }),
        );
    }

    for task in graph.tasks() {
        if !vis.is_visible(task.id) {
            continue;
        }
        if let Some(parent) = vis.parent_of(task.id) {
            dg.set_parent(&key(task.id), Some(&key(parent)));
        }
    }

    // Dependencies, re-routed onto whichever boxes are actually visible.
    let rerouted = reroute_blocks(graph, &vis);
    for ((from, to), _) in &rerouted {
        dg.set_edge(key(*from), key(*to), Some(EdgeLabel::default()), None);
    }

    dagre_layout(&mut dg, Some(dagre_options(opts)));

    // ---- read results back ----

    let mut nodes: Vec<PositionedNode> = graph
        .tasks()
        .filter(|t| vis.is_visible(t.id))
        .filter_map(|t| {
            let n = dg.node(&key(t.id))?;
            let (cx, cy) = (n.x?, n.y?);
            Some(PositionedNode {
                id: t.id,
                rect: Rect {
                    x: cx - n.width / 2.0,
                    y: cy - n.height / 2.0,
                    w: n.width,
                    h: n.height,
                },
                depth: vis.depth(t.id),
                is_cluster: vis.is_cluster(t.id),
                is_collapsed: opts.collapsed.contains(&t.id) && !graph.children(t.id).is_empty(),
                parent: vis.parent_of(t.id),
                lines: measured
                    .get(&t.id)
                    .map(|(lines, _)| lines.clone())
                    .unwrap_or_default(),
                font_size: measured
                    .get(&t.id)
                    .map(|(_, font)| *font)
                    .unwrap_or(opts.font_size),
                badge: opts.badges.get(&t.id).filter(|b| !b.is_empty()).cloned(),
            })
        })
        .collect();

    // Shallowest first so a renderer can draw in order and have children land
    // on top of their container. `sort_by_key` is stable, so creation order is
    // preserved within a depth.
    nodes.sort_by_key(|n| n.depth);

    let mut edges: Vec<EdgePath> = rerouted
        .iter()
        .filter_map(|((from, to), behind)| {
            let e = dg.edge(&key(*from), &key(*to), None)?;
            Some(EdgePath {
                from: *from,
                to: *to,
                points: e
                    .points
                    .iter()
                    .map(|p| Point { x: p.x, y: p.y })
                    .collect(),
                sources: behind.clone(),
            })
        })
        .collect();
    edges.sort_by_key(|e| (e.from, e.to));

    Layout {
        bounds: bounds_of(&nodes, &edges),
        nodes,
        edges,
    }
}

fn dagre_options(opts: &Options) -> dagre::LayoutOptions {
    dagre::LayoutOptions {
        // Blockers come before what they block along the flow axis.
        rankdir: opts.flow.rankdir(),
        nodesep: opts.nodesep,
        ranksep: opts.ranksep,
        marginx: 16.0,
        marginy: 16.0,
        ..Default::default()
    }
}

/// Which tasks are drawn, how deep, and whether they are containers.
///
/// Two independent things remove a task from the diagram and they behave
/// differently, so they are resolved together here:
///
/// - **Collapsed** — the task is inside a box that has been closed up. The box
///   stands in for it, so edges re-route onto the box.
/// - **Hidden** — the task has been filtered out. Nothing stands in for it, so
///   edges touching it disappear entirely.
struct Visibility {
    /// Topmost collapsed ancestor of each task, if any. Edges touching such a
    /// task re-route to that ancestor.
    anchor: HashMap<TaskId, TaskId>,
    drawn: HashSet<TaskId>,
    /// Nearest *drawn* ancestor, which may skip over filtered-out ones.
    parent: HashMap<TaskId, TaskId>,
    depth: HashMap<TaskId, usize>,
    /// Drawn tasks enclosing at least one other drawn task.
    containers: HashSet<TaskId>,
}

impl Visibility {
    fn new(graph: &TaskGraph, collapsed: &HashSet<TaskId>, hidden: &HashSet<TaskId>) -> Self {
        let mut anchor = HashMap::new();
        for task in graph.tasks() {
            // Walk to the root. Safe unguarded: containment is a forest.
            let mut chain = Vec::new();
            let mut cursor = graph.parent(task.id);
            while let Some(p) = cursor {
                chain.push(p);
                cursor = graph.parent(p);
            }
            // The *topmost* collapsed ancestor wins: collapsing an outer box
            // must subsume anything an inner collapsed box would have anchored.
            if let Some(top) = chain.iter().rev().find(|a| collapsed.contains(a)) {
                anchor.insert(task.id, *top);
            }
        }

        let drawn: HashSet<TaskId> = graph
            .tasks()
            .map(|t| t.id)
            .filter(|id| !hidden.contains(id) && !anchor.contains_key(id))
            .collect();

        // Filtering a container out promotes its children to the nearest
        // surviving ancestor rather than taking them along: a finished parent
        // must not drag unfinished work off the diagram with it.
        let mut parent = HashMap::new();
        for id in &drawn {
            let mut cursor = graph.parent(*id);
            while let Some(candidate) = cursor {
                if drawn.contains(&candidate) {
                    parent.insert(*id, candidate);
                    break;
                }
                cursor = graph.parent(candidate);
            }
        }

        // A collapsed box has no drawn children, so it never lands here — which
        // is right: it is a closed card, not a container.
        let containers: HashSet<TaskId> = parent.values().copied().collect();

        let mut depth = HashMap::new();
        for id in &drawn {
            let mut levels = 0usize;
            let mut cursor = parent.get(id).copied();
            while let Some(p) = cursor {
                levels += 1;
                cursor = parent.get(&p).copied();
            }
            depth.insert(*id, levels);
        }

        Self {
            anchor,
            drawn,
            parent,
            depth,
            containers,
        }
    }

    fn is_visible(&self, id: TaskId) -> bool {
        self.drawn.contains(&id)
    }

    fn parent_of(&self, id: TaskId) -> Option<TaskId> {
        self.parent.get(&id).copied()
    }

    fn is_cluster(&self, id: TaskId) -> bool {
        self.containers.contains(&id)
    }

    fn depth(&self, id: TaskId) -> usize {
        self.depth.get(&id).copied().unwrap_or(0)
    }

    /// The box an edge endpoint should attach to, or `None` when the endpoint
    /// was filtered out and nothing stands in for it.
    fn anchor_of(&self, id: TaskId) -> Option<TaskId> {
        let candidate = self.anchor.get(&id).copied().unwrap_or(id);
        self.drawn.contains(&candidate).then_some(candidate)
    }
}

/// One drawn arrow: the boxes it connects, and the real edges behind it.
type Rerouted = ((TaskId, TaskId), Vec<(TaskId, TaskId)>);

/// Project `Blocks` edges onto currently visible boxes.
///
/// Two things must happen or a collapsed view starts lying: an edge touching a
/// hidden subtask re-attaches to the box that hides it, and edges that become
/// duplicates after that collapse into one (carrying a count, so the UI can say
/// "3 dependencies" rather than implying one).
///
/// Edges wholly inside a collapsed box disappear — both endpoints land on the
/// same anchor, which would otherwise draw as a meaningless self-loop.
fn reroute_blocks(
    graph: &TaskGraph,
    vis: &Visibility,
) -> Vec<Rerouted> {
    let mut sources: HashMap<(TaskId, TaskId), Vec<(TaskId, TaskId)>> = HashMap::new();
    let mut order: Vec<(TaskId, TaskId)> = Vec::new();

    for (from, to, kind) in graph.edges() {
        if kind != EdgeKind::Blocks {
            continue;
        }
        // A `None` anchor means the endpoint was filtered out entirely, so the
        // dependency has nothing left to attach to.
        let (Some(a), Some(b)) = (vis.anchor_of(from), vis.anchor_of(to)) else {
            continue;
        };
        if a == b {
            continue;
        }
        let entry = sources.entry((a, b)).or_default();
        if entry.is_empty() {
            order.push((a, b));
        }
        entry.push((from, to));
    }

    order
        .into_iter()
        .map(|pair| {
            let behind = sources[&pair].clone();
            (pair, behind)
        })
        .collect()
}

fn bounds_of(nodes: &[PositionedNode], edges: &[EdgePath]) -> Rect {
    let mut min = Point {
        x: f64::INFINITY,
        y: f64::INFINITY,
    };
    let mut max = Point {
        x: f64::NEG_INFINITY,
        y: f64::NEG_INFINITY,
    };

    let mut absorb = |x: f64, y: f64| {
        min.x = min.x.min(x);
        min.y = min.y.min(y);
        max.x = max.x.max(x);
        max.y = max.y.max(y);
    };

    for n in nodes {
        absorb(n.rect.x, n.rect.y);
        absorb(n.rect.right(), n.rect.bottom());
    }
    for e in edges {
        for p in &e.points {
            absorb(p.x, p.y);
        }
    }

    if !min.x.is_finite() {
        return Rect {
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
        };
    }
    Rect {
        x: min.x,
        y: min.y,
        w: max.x - min.x,
        h: max.y - min.y,
    }
}

fn key(id: TaskId) -> String {
    id.as_uuid().to_string()
}
