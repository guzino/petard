// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Two-lane semantic IR Graph layout, memory grouping, port slotting, and collision-free routing.

use super::feed::{display_for, DisplayInfo, IrGraphDto, IrNodeDto};
use super::ViewTransform;
use eframe::egui::{Pos2, Rect, Vec2};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const CARD_W_LOGIC: f32 = 208.0;
pub const CARD_W_MEMORY: f32 = 196.0;
pub const HEADER_H: f32 = 24.0;
pub const PRIMARY_H: f32 = 18.0;
pub const ROW_H: f32 = 15.0;
pub const PAD_BOTTOM: f32 = 10.0;

const COL_GUTTER: f32 = 72.0;
const ROW_GAP: f32 = 28.0;
const LANE_CHANNEL: f32 = 64.0;
const MEM_MAX_PER_ROW: usize = 4;
const MEM_COL_GAP: f32 = 44.0;
const MEM_ROW_GAP: f32 = 36.0;
const GROUP_PAD_X: f32 = 12.0;
const GROUP_HEADER_H: f32 = 28.0;
const GROUP_PAD_BOTTOM: f32 = 12.0;
const GROUP_INNER_GAP: f32 = 12.0;
const CORNER_RADIUS: f32 = 8.0;

#[derive(Debug, Clone)]
pub enum CardKind {
    Node,
    MemoryGroup {
        key: String,
        #[allow(dead_code)]
        member_ids: Vec<String>,
        #[allow(dead_code)]
        expanded: bool,
    },
}

#[derive(Debug, Clone)]
pub struct LaidCard {
    pub id: String,
    pub kind: CardKind,
    pub class: String,
    pub display: DisplayInfo,
    pub rect: Rect,
    pub expand_rect: Option<Rect>,
    #[allow(dead_code)]
    pub dimmed: bool,
    #[allow(dead_code)]
    pub raw_node_id: Option<String>,
    pub props: BTreeMap<String, Value>,
}

#[derive(Debug, Clone)]
pub enum RouteGeometry {
    Bezier([Pos2; 4]),
    Polyline(Vec<Pos2>),
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct EdgeRoute {
    pub id: String,
    pub kind: String,
    pub from_card: String,
    pub to_card: String,
    pub flow: String,
    pub derived: bool,
    pub geometry: RouteGeometry,
}

#[derive(Debug, Clone)]
pub struct GroupFrame {
    pub key: String,
    pub rect: Rect,
    pub collapse_rect: Rect,
}

#[derive(Debug, Clone, Default)]
pub struct LaidGraph {
    pub version: u32,
    pub source: String,
    pub node_count: usize,
    pub edge_count: usize,
    pub truncated: bool,
    /// Number of past processes that can be toggled by the header chip when a live process exists.
    /// Remains non-zero even when `show_past_processes` is true so the header renders `Hide N past`.
    #[allow(dead_code)]
    pub hidden_past_processes: usize,
    pub focus_card_id: Option<String>,
    pub cards: Vec<LaidCard>,
    pub group_frames: Vec<GroupFrame>,
    pub routes: Vec<EdgeRoute>,
}

pub struct LayoutOptions<'a> {
    pub expanded_groups: &'a HashSet<String>,
    pub show_past_processes: bool,
    /// When false, `derived` edges (inferred `within` memory links) are neither routed nor
    /// counted for lane ordering, which also hides their legend entry.
    pub show_derived_edges: bool,
}

pub fn card_size(kind: &CardKind, class: &str, display: &DisplayInfo) -> Vec2 {
    let w = if class == "memory" {
        CARD_W_MEMORY
    } else {
        CARD_W_LOGIC
    };
    let rows = display.rows.len().min(3) as f32;
    let tag_pad = if display.tag.is_some() || matches!(kind, CardKind::MemoryGroup { .. }) {
        4.0
    } else {
        0.0
    };
    let h = HEADER_H + PRIMARY_H + rows * ROW_H + PAD_BOTTOM + tag_pad;
    Vec2::new(w, h)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PortSide {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Debug, Clone)]
struct CardMeta {
    lane: u8, // 0 = Lane A, 1 = Lane B
    col: i32, // Lane A column (-1..=3) or Lane B col (0..4)
    has_card_below_in_col: bool,
    expanded_group_frame: Option<Rect>,
    expanded_segment_index: usize,
    gutter_left_x: f32,
    gutter_right_x: f32,
    row_channel_y: Option<f32>,
}

type PortBucketMap = HashMap<(String, PortSide), Vec<(f32, usize, bool)>>;

#[derive(Debug, Clone)]
struct ResolvedEdge {
    id: String,
    kind: String,
    from_card: String,
    to_card: String,
    flow: String,
    derived: bool,
}

pub fn layout_graph(graph: &IrGraphDto, opts: &LayoutOptions<'_>) -> LaidGraph {
    if graph.nodes.is_empty() {
        return LaidGraph {
            version: graph.version,
            source: graph.source.clone(),
            node_count: graph.node_count,
            edge_count: graph.edge_count,
            truncated: graph.truncated,
            ..Default::default()
        };
    }

    // 1. Classify processes (live vs past) and determine focus card.
    let mut live_processes: Vec<&IrNodeDto> = Vec::new();
    let mut past_processes: Vec<&IrNodeDto> = Vec::new();
    for node in &graph.nodes {
        if node.kind == "process" {
            if is_past_process(node) {
                past_processes.push(node);
            } else {
                live_processes.push(node);
            }
        }
    }

    let has_live_process = !live_processes.is_empty();
    let hidden_past_processes = if has_live_process {
        past_processes.len()
    } else {
        0
    };

    let mut hidden_ids: HashSet<&str> = HashSet::new();
    if has_live_process && !opts.show_past_processes {
        for p in &past_processes {
            hidden_ids.insert(p.id.as_str());
        }
    }

    let focus_card_id = pick_focus_card(graph, &live_processes, &past_processes, &hidden_ids);

    // 2. Partition visible nodes into Lane A (logic) and Lane B (memory_region).
    let mut lane_a_cols: BTreeMap<i32, Vec<&IrNodeDto>> = BTreeMap::new();
    let mut mem_groups: BTreeMap<String, Vec<&IrNodeDto>> = BTreeMap::new();

    for node in &graph.nodes {
        if hidden_ids.contains(node.id.as_str()) {
            continue;
        }
        if node.kind == "memory_region" {
            let key = memory_group_key(node);
            mem_groups.entry(key).or_default().push(node);
        } else {
            let col = lane_a_column(node, has_live_process);
            lane_a_cols.entry(col).or_default().push(node);
        }
    }

    // 3. Deterministic initial order + one left-to-right barycenter sweep for Lane A.
    let mut layout_adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for e in &graph.edges {
        if hidden_ids.contains(e.from.as_str())
            || hidden_ids.contains(e.to.as_str())
            || (e.derived && !opts.show_derived_edges)
        {
            continue;
        }
        // maps_to, patches, covers, within count as child -> parent for layout ordering.
        let (parent, child) =
            if matches!(e.kind.as_str(), "maps_to" | "patches" | "covers" | "within") {
                (e.to.as_str(), e.from.as_str())
            } else {
                (e.from.as_str(), e.to.as_str())
            };
        layout_adj.entry(child).or_default().push(parent);
        layout_adj.entry(parent).or_default().push(child);
    }

    for nodes in lane_a_cols.values_mut() {
        nodes.sort_by(|a, b| {
            kind_sort_rank(&a.kind)
                .cmp(&kind_sort_rank(&b.kind))
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    let mut row_pos: HashMap<&str, f32> = HashMap::new();
    let col_keys: Vec<i32> = lane_a_cols.keys().copied().collect();
    for (ci, col) in col_keys.iter().enumerate() {
        if let Some(nodes) = lane_a_cols.get_mut(col) {
            if ci > 0 {
                nodes.sort_by(|a, b| {
                    let ba = barycenter(a.id.as_str(), &layout_adj, &row_pos);
                    let bb = barycenter(b.id.as_str(), &layout_adj, &row_pos);
                    ba.total_cmp(&bb)
                        .then_with(|| kind_sort_rank(&a.kind).cmp(&kind_sort_rank(&b.kind)))
                        .then_with(|| a.id.cmp(&b.id))
                });
            }
            for (ri, n) in nodes.iter().enumerate() {
                row_pos.insert(n.id.as_str(), ri as f32);
            }
        }
    }

    // 4. Position Lane A cards.
    let mut cards: Vec<LaidCard> = Vec::new();
    let mut meta_by_card: HashMap<String, CardMeta> = HashMap::new();
    let mut node_to_card: HashMap<String, String> = HashMap::new();

    struct PreparedCol<'a> {
        col: i32,
        width: f32,
        height: f32,
        items: Vec<(&'a IrNodeDto, DisplayInfo, Vec2, bool)>,
    }

    let mut prepared_cols: Vec<PreparedCol<'_>> = Vec::new();
    let mut lane_a_height: f32 = 0.0;

    for col in &col_keys {
        let Some(nodes) = lane_a_cols.get(col) else {
            continue;
        };
        let mut items = Vec::with_capacity(nodes.len());
        let mut col_w = CARD_W_LOGIC;
        let mut col_h = 0.0_f32;
        for (idx, n) in nodes.iter().enumerate() {
            let mut display = display_for(n);
            let dimmed = display.dimmed || (has_live_process && is_past_process(n));
            display.dimmed = dimmed;
            let sz = card_size(&CardKind::Node, &n.class, &display);
            col_w = col_w.max(sz.x);
            col_h += sz.y;
            if idx > 0 {
                col_h += ROW_GAP;
            }
            items.push((*n, display, sz, dimmed));
        }
        lane_a_height = lane_a_height.max(col_h);
        prepared_cols.push(PreparedCol {
            col: *col,
            width: col_w,
            height: col_h,
            items,
        });
    }

    let mut col_x = 0.0_f32;
    for (ci, pcol) in prepared_cols.iter().enumerate() {
        let mut y = (lane_a_height - pcol.height) * 0.5;
        let col_left_gutter = if ci == 0 {
            col_x - 24.0
        } else {
            col_x - COL_GUTTER * 0.5
        };
        let col_right_gutter = col_x + pcol.width + COL_GUTTER * 0.5;
        let count = pcol.items.len();

        for (ri, (n, display, sz, dimmed)) in pcol.items.iter().enumerate() {
            let x = col_x + (pcol.width - sz.x) * 0.5;
            let rect = Rect::from_min_size(Pos2::new(x, y), *sz);
            node_to_card.insert(n.id.clone(), n.id.clone());
            meta_by_card.insert(
                n.id.clone(),
                CardMeta {
                    lane: 0,
                    col: pcol.col,
                    has_card_below_in_col: ri + 1 < count,
                    expanded_group_frame: None,
                    expanded_segment_index: 0,
                    gutter_left_x: col_left_gutter,
                    gutter_right_x: col_right_gutter,
                    row_channel_y: None,
                },
            );
            cards.push(LaidCard {
                id: n.id.clone(),
                kind: CardKind::Node,
                class: n.class.clone(),
                display: display.clone(),
                rect,
                expand_rect: None,
                dimmed: *dimmed,
                raw_node_id: Some(n.id.clone()),
                props: n.props.clone(),
            });
            y += sz.y + ROW_GAP;
        }
        col_x += pcol.width + COL_GUTTER;
    }

    // 5. Build and position Lane B memory groups (max 4 per row).
    let mut ordered_groups: Vec<(u64, String, Vec<&IrNodeDto>)> = mem_groups
        .into_iter()
        .map(|(key, mut members)| {
            members.sort_by(|a, b| {
                mem_start(a)
                    .cmp(&mem_start(b))
                    .then_with(|| a.id.cmp(&b.id))
            });
            let first_start = members.first().map(|m| mem_start(m)).unwrap_or(u64::MAX);
            (first_start, key, members)
        })
        .collect();
    ordered_groups.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut group_frames: Vec<GroupFrame> = Vec::new();
    let lane_b_start_y = if prepared_cols.is_empty() {
        0.0
    } else {
        lane_a_height + LANE_CHANNEL
    };

    let mut cur_y = lane_b_start_y;
    for (row_idx, chunk) in ordered_groups.chunks(MEM_MAX_PER_ROW).enumerate() {
        let mut slot_widths: Vec<f32> = Vec::with_capacity(chunk.len());
        let mut slot_heights: Vec<f32> = Vec::with_capacity(chunk.len());

        for (_, key, members) in chunk {
            let expanded = members.len() > 1 && opts.expanded_groups.contains(key);
            if expanded {
                let mut inner_h = 0.0_f32;
                for (i, m) in members.iter().enumerate() {
                    let disp = display_for(m);
                    inner_h += card_size(&CardKind::Node, "memory", &disp).y;
                    if i > 0 {
                        inner_h += GROUP_INNER_GAP;
                    }
                }
                slot_widths.push(CARD_W_MEMORY + GROUP_PAD_X * 2.0);
                slot_heights.push(GROUP_HEADER_H + inner_h + GROUP_PAD_BOTTOM);
            } else if members.len() == 1 {
                let disp = display_for(members[0]);
                let sz = card_size(&CardKind::Node, "memory", &disp);
                slot_widths.push(sz.x);
                slot_heights.push(sz.y);
            } else {
                let (disp, _) = collapsed_group_display(key, members);
                let kind = CardKind::MemoryGroup {
                    key: key.clone(),
                    member_ids: members.iter().map(|m| m.id.clone()).collect(),
                    expanded: false,
                };
                let sz = card_size(&kind, "memory", &disp);
                slot_widths.push(sz.x);
                slot_heights.push(sz.y);
            }
        }

        let row_h = slot_heights.iter().copied().fold(0.0_f32, f32::max);
        let row_channel_y = if row_idx > 0 {
            Some(cur_y - MEM_ROW_GAP * 0.5)
        } else {
            None
        };

        let mut x = 0.0_f32;
        for (slot_i, (_, key, members)) in chunk.iter().enumerate() {
            let sw = slot_widths[slot_i];
            let sh = slot_heights[slot_i];
            let left_gutter = if slot_i == 0 {
                x - 20.0
            } else {
                x - MEM_COL_GAP * 0.5
            };
            let right_gutter = x + sw + MEM_COL_GAP * 0.5;

            let expanded = members.len() > 1 && opts.expanded_groups.contains(key);
            if expanded {
                let frame_rect = Rect::from_min_size(Pos2::new(x, cur_y), Vec2::new(sw, sh));
                let collapse_rect = Rect::from_min_max(
                    Pos2::new(frame_rect.right() - 56.0, frame_rect.top() + 4.0),
                    Pos2::new(frame_rect.right() - 8.0, frame_rect.top() + 24.0),
                );
                group_frames.push(GroupFrame {
                    key: key.clone(),
                    rect: frame_rect,
                    collapse_rect,
                });

                let mut seg_y = frame_rect.top() + GROUP_HEADER_H;
                for (si, m) in members.iter().enumerate() {
                    let disp = display_for(m);
                    let sz = card_size(&CardKind::Node, "memory", &disp);
                    let rect =
                        Rect::from_min_size(Pos2::new(frame_rect.left() + GROUP_PAD_X, seg_y), sz);
                    node_to_card.insert(m.id.clone(), m.id.clone());
                    meta_by_card.insert(
                        m.id.clone(),
                        CardMeta {
                            lane: 1,
                            col: slot_i as i32,
                            has_card_below_in_col: si + 1 < members.len(),
                            expanded_group_frame: Some(frame_rect),
                            expanded_segment_index: si,
                            gutter_left_x: left_gutter,
                            gutter_right_x: right_gutter,
                            row_channel_y,
                        },
                    );
                    cards.push(LaidCard {
                        id: m.id.clone(),
                        kind: CardKind::Node,
                        class: "memory".into(),
                        display: disp,
                        rect,
                        expand_rect: None,
                        dimmed: false,
                        raw_node_id: Some(m.id.clone()),
                        props: m.props.clone(),
                    });
                    seg_y += sz.y + GROUP_INNER_GAP;
                }
            } else if members.len() == 1 {
                let m = members[0];
                let disp = display_for(m);
                let sz = card_size(&CardKind::Node, "memory", &disp);
                let rect = Rect::from_min_size(Pos2::new(x, cur_y), sz);
                node_to_card.insert(m.id.clone(), m.id.clone());
                meta_by_card.insert(
                    m.id.clone(),
                    CardMeta {
                        lane: 1,
                        col: slot_i as i32,
                        has_card_below_in_col: false,
                        expanded_group_frame: None,
                        expanded_segment_index: 0,
                        gutter_left_x: left_gutter,
                        gutter_right_x: right_gutter,
                        row_channel_y,
                    },
                );
                cards.push(LaidCard {
                    id: m.id.clone(),
                    kind: CardKind::Node,
                    class: "memory".into(),
                    display: disp,
                    rect,
                    expand_rect: None,
                    dimmed: false,
                    raw_node_id: Some(m.id.clone()),
                    props: m.props.clone(),
                });
            } else {
                let card_id = format!("mem_group:{key}");
                let member_ids: Vec<String> = members.iter().map(|m| m.id.clone()).collect();
                let (disp, props) = collapsed_group_display(key, members);
                let kind = CardKind::MemoryGroup {
                    key: key.clone(),
                    member_ids,
                    expanded: false,
                };
                let sz = card_size(&kind, "memory", &disp);
                let rect = Rect::from_min_size(Pos2::new(x, cur_y), sz);
                let expand_rect = Rect::from_min_max(
                    Pos2::new(rect.right() - 44.0, rect.bottom() - 22.0),
                    Pos2::new(rect.right() - 6.0, rect.bottom() - 4.0),
                );
                for m in members {
                    node_to_card.insert(m.id.clone(), card_id.clone());
                }
                meta_by_card.insert(
                    card_id.clone(),
                    CardMeta {
                        lane: 1,
                        col: slot_i as i32,
                        has_card_below_in_col: false,
                        expanded_group_frame: None,
                        expanded_segment_index: 0,
                        gutter_left_x: left_gutter,
                        gutter_right_x: right_gutter,
                        row_channel_y,
                    },
                );
                cards.push(LaidCard {
                    id: card_id,
                    kind,
                    class: "memory".into(),
                    display: disp,
                    rect,
                    expand_rect: Some(expand_rect),
                    dimmed: false,
                    raw_node_id: None,
                    props,
                });
            }

            x += sw + MEM_COL_GAP;
        }

        cur_y += row_h + MEM_ROW_GAP;
    }

    // 6. Resolve edges onto visible cards and deduplicate collapsed group edges.
    let mut resolved_edges: Vec<ResolvedEdge> = Vec::new();
    let mut seen_collapsed: HashSet<(String, String, String)> = HashSet::new();

    for e in &graph.edges {
        if e.derived && !opts.show_derived_edges {
            continue;
        }
        let (Some(src), Some(dst)) = (node_to_card.get(&e.from), node_to_card.get(&e.to)) else {
            continue;
        };
        if src == dst {
            continue;
        }
        let dedup_key = (src.clone(), dst.clone(), e.kind.clone());
        if !seen_collapsed.insert(dedup_key) {
            continue;
        }
        resolved_edges.push(ResolvedEdge {
            id: e.id.clone(),
            kind: e.kind.clone(),
            from_card: src.clone(),
            to_card: dst.clone(),
            flow: e.flow.clone(),
            derived: e.derived,
        });
    }

    // 7. Compute port sides, sort ports per side, and generate collision-free routes.
    let card_map: HashMap<&str, &LaidCard> = cards.iter().map(|c| (c.id.as_str(), c)).collect();
    let lane_a_bottom = lane_a_height;
    let lane_a_top = 0.0_f32;

    let mut side_assignments: Vec<(PortSide, PortSide)> = Vec::with_capacity(resolved_edges.len());
    let mut port_buckets: PortBucketMap = HashMap::new();

    for (ei, e) in resolved_edges.iter().enumerate() {
        let (Some(src_card), Some(dst_card)) = (
            card_map.get(e.from_card.as_str()),
            card_map.get(e.to_card.as_str()),
        ) else {
            side_assignments.push((PortSide::Right, PortSide::Left));
            continue;
        };
        let (Some(src_meta), Some(dst_meta)) =
            (meta_by_card.get(&e.from_card), meta_by_card.get(&e.to_card))
        else {
            side_assignments.push((PortSide::Right, PortSide::Left));
            continue;
        };

        let (src_side, dst_side) = choose_port_sides(src_meta, dst_meta);
        side_assignments.push((src_side, dst_side));

        let src_sort = sort_coord(src_side, dst_card.rect.center());
        let dst_sort = sort_coord(dst_side, src_card.rect.center());
        port_buckets
            .entry((e.from_card.clone(), src_side))
            .or_default()
            .push((src_sort, ei, true));
        port_buckets
            .entry((e.to_card.clone(), dst_side))
            .or_default()
            .push((dst_sort, ei, false));
    }

    // Assign exact port coordinates per (edge_index, is_src).
    let mut port_pos: HashMap<(usize, bool), Pos2> = HashMap::new();
    for ((card_id, side), mut list) in port_buckets {
        let Some(card) = card_map.get(card_id.as_str()) else {
            continue;
        };
        list.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let n = list.len();
        for (idx, (_, ei, is_src)) in list.into_iter().enumerate() {
            let t = if n <= 1 {
                0.5
            } else {
                (idx as f32 + 0.5) / (n as f32)
            };
            port_pos.insert((ei, is_src), port_point(card.rect, side, t));
        }
    }

    // Build routes with separate channel tracks so parallel corridors stay visually distinct.
    let mut top_skip_track = 0usize;
    let mut bot_skip_track = 0usize;
    let mut same_col_track = 0usize;
    let mut cross_derived_track = 0usize;
    let bus_base_y = lane_a_bottom + LANE_CHANNEL * 0.58;

    let mut routes = Vec::with_capacity(resolved_edges.len());
    for (ei, e) in resolved_edges.into_iter().enumerate() {
        let (Some(src_meta), Some(dst_meta)) =
            (meta_by_card.get(&e.from_card), meta_by_card.get(&e.to_card))
        else {
            continue;
        };
        let (Some(&p_start), Some(&p_end)) =
            (port_pos.get(&(ei, true)), port_pos.get(&(ei, false)))
        else {
            continue;
        };
        let (src_side, dst_side) = side_assignments[ei];

        let geometry = if src_meta.lane == 0 && dst_meta.lane == 0 {
            let col_diff = (dst_meta.col - src_meta.col).abs();
            if col_diff == 1 {
                // Adjacent Lane A columns: cubic Bezier strictly inside the 72 px gutter.
                let dx = (p_end.x - p_start.x).abs();
                let off = (0.5 * dx).max(40.0).min(dx * 0.65);
                let dir = if p_end.x >= p_start.x { 1.0 } else { -1.0 };
                let p1 = Pos2::new(p_start.x + dir * off, p_start.y);
                let p2 = Pos2::new(p_end.x - dir * off, p_end.y);
                RouteGeometry::Bezier([p_start, p1, p2, p_end])
            } else if col_diff == 0 {
                // Same Lane A column: route via the empty right gutter.
                let gx = src_meta.gutter_right_x - 10.0 + (same_col_track as f32) * 8.0;
                same_col_track += 1;
                let pts = vec![
                    p_start,
                    Pos2::new(gx, p_start.y),
                    Pos2::new(gx, p_end.y),
                    p_end,
                ];
                RouteGeometry::Polyline(round_orthogonal_path(&pts, CORNER_RADIUS))
            } else {
                // Non-adjacent Lane A columns (e.g. col 2 -> col 0): route around top or bottom corridor.
                let use_top = p_start.y <= lane_a_height * 0.5;
                let corridor_y = if use_top {
                    let y = lane_a_top - 18.0 - (top_skip_track as f32) * 10.0;
                    top_skip_track += 1;
                    y
                } else {
                    let y = lane_a_bottom + 14.0 + (bot_skip_track as f32) * 10.0;
                    bot_skip_track += 1;
                    y
                };
                let src_gx = if src_side == PortSide::Left {
                    src_meta.gutter_left_x + 8.0
                } else {
                    src_meta.gutter_right_x - 8.0
                };
                let dst_gx = if dst_side == PortSide::Right {
                    dst_meta.gutter_right_x - 8.0
                } else {
                    dst_meta.gutter_left_x + 8.0
                };
                let pts = vec![
                    p_start,
                    Pos2::new(src_gx, p_start.y),
                    Pos2::new(src_gx, corridor_y),
                    Pos2::new(dst_gx, corridor_y),
                    Pos2::new(dst_gx, p_end.y),
                    p_end,
                ];
                RouteGeometry::Polyline(round_orthogonal_path(&pts, CORNER_RADIUS))
            }
        } else if src_meta.lane == 0 && dst_meta.lane == 1 {
            // Cross-lane (Lane A -> Lane B): orthogonal bus through the 64 px channel.
            let bus_y = if e.derived {
                let y = bus_base_y + 10.0 + (cross_derived_track as f32) * 8.0;
                cross_derived_track += 1;
                y.min(lane_b_start_y - 10.0)
            } else {
                bus_base_y
            };

            let mut pts: Vec<Pos2> = vec![p_start];
            // Step out from source to the horizontal bus without hitting cards below in src's column.
            let bus_entry_x = if src_side == PortSide::Bottom {
                p_start.x
            } else {
                let gx = src_meta.gutter_right_x - 8.0;
                pts.push(Pos2::new(gx, p_start.y));
                gx
            };
            pts.push(Pos2::new(bus_entry_x, bus_y));

            if dst_side == PortSide::Left {
                // Expanded segment > 0 inside a group frame: run down left gutter of the group.
                let gx = dst_meta.gutter_left_x;
                pts.push(Pos2::new(gx, bus_y));
                pts.push(Pos2::new(gx, p_end.y));
                pts.push(p_end);
            } else if let Some(row_ch_y) = dst_meta.row_channel_y {
                // Lane B row >= 1: drop through empty vertical memory gutter, then row channel.
                let gx = dst_meta.gutter_left_x;
                pts.push(Pos2::new(gx, bus_y));
                pts.push(Pos2::new(gx, row_ch_y));
                pts.push(Pos2::new(p_end.x, row_ch_y));
                pts.push(p_end);
            } else {
                // Lane B row 0: drop straight down from horizontal bus to top port.
                pts.push(Pos2::new(p_end.x, bus_y));
                pts.push(p_end);
            }
            RouteGeometry::Polyline(round_orthogonal_path(&pts, CORNER_RADIUS))
        } else {
            // Lane B -> Lane A or Lane B -> Lane B: route through the channel cleanly.
            let mid_y = bus_base_y;
            let mut pts = vec![p_start];
            if src_side == PortSide::Left {
                pts.push(Pos2::new(src_meta.gutter_left_x, p_start.y));
                pts.push(Pos2::new(src_meta.gutter_left_x, mid_y));
            } else {
                pts.push(Pos2::new(p_start.x, mid_y));
            }
            if dst_side == PortSide::Left {
                pts.push(Pos2::new(dst_meta.gutter_left_x, mid_y));
                pts.push(Pos2::new(dst_meta.gutter_left_x, p_end.y));
            } else {
                pts.push(Pos2::new(p_end.x, mid_y));
            }
            pts.push(p_end);
            RouteGeometry::Polyline(round_orthogonal_path(&pts, CORNER_RADIUS))
        };

        routes.push(EdgeRoute {
            id: e.id,
            kind: e.kind,
            from_card: e.from_card,
            to_card: e.to_card,
            flow: e.flow,
            derived: e.derived,
            geometry,
        });
    }

    LaidGraph {
        version: graph.version,
        source: graph.source.clone(),
        node_count: graph.node_count,
        edge_count: graph.edge_count,
        truncated: graph.truncated,
        hidden_past_processes,
        focus_card_id,
        cards,
        group_frames,
        routes,
    }
}

/// Opening view transform: fit when `fit >= 0.85` (clamped `0.85..=1.0`), else `0.85` centered on focus card.
/// World gap left above or beside the first whole card when the initial view snaps past a
/// card its edge would cut.
const SNAP_GAP: f32 = 12.0;

pub fn initial_view(graph: &LaidGraph, canvas: Rect) -> ViewTransform {
    let Some(bounds) = graph_bounds(graph) else {
        return ViewTransform::default();
    };
    let pad = 32.0;
    let gw = (bounds.width() + pad * 2.0).max(1.0);
    let gh = (bounds.height() + pad * 2.0).max(1.0);
    let fit = (canvas.width() / gw).min(canvas.height() / gh);

    if fit >= 0.85 {
        let zoom = fit.clamp(0.85, 1.0);
        center_world_point(bounds.center(), canvas, zoom)
    } else {
        // Too large to fit at a readable zoom: open at the graph's top-left corner, shifted
        // only as far as needed to show the whole focus card. Centring the focus card used to
        // open mid-graph with cards cut at every edge (#993 M3).
        let zoom = 0.85;
        let focus = graph
            .focus_card_id
            .as_deref()
            .and_then(|id| graph.cards.iter().find(|c| c.id == id))
            .map(|c| c.rect)
            .unwrap_or(Rect::from_min_size(bounds.min, Vec2::ZERO));
        let view = canvas.size() / zoom;
        let axis = |lo: f32, hi: f32, f_lo: f32, f_hi: f32, span: f32| {
            let start = lo - pad;
            let max_start = (hi + pad - span).max(start);
            // Smallest start that still shows the focus card's far edge.
            let need = (f_hi + pad - span).max(start);
            // A focus card larger than the view keeps its near edge visible.
            need.min(f_lo - pad).max(start).min(max_start)
        };
        // A card cut by the view's top or left edge moves out of view instead, as far as
        // the focus card's near edge allows.
        let snap = |start: f32, spans: &[(f32, f32)], limit: f32| {
            let mut s = start;
            for _ in 0..spans.len() {
                let Some(hi) = spans
                    .iter()
                    .filter(|(lo, hi)| *lo < s - 0.5 && s < *hi)
                    .map(|(_, hi)| *hi)
                    .reduce(f32::max)
                else {
                    break;
                };
                if hi + SNAP_GAP > limit {
                    break;
                }
                s = hi + SNAP_GAP;
            }
            s
        };
        let mut left = axis(
            bounds.left(),
            bounds.right(),
            focus.left(),
            focus.right(),
            view.x,
        );
        let mut top = axis(
            bounds.top(),
            bounds.bottom(),
            focus.top(),
            focus.bottom(),
            view.y,
        );
        let y_spans: Vec<(f32, f32)> = graph
            .cards
            .iter()
            .filter(|c| c.rect.right() > left && c.rect.left() < left + view.x)
            .map(|c| (c.rect.top(), c.rect.bottom()))
            .collect();
        top = snap(top, &y_spans, focus.top() - pad);
        let x_spans: Vec<(f32, f32)> = graph
            .cards
            .iter()
            .filter(|c| c.rect.bottom() > top && c.rect.top() < top + view.y)
            .map(|c| (c.rect.left(), c.rect.right()))
            .collect();
        left = snap(left, &x_spans, focus.left() - pad);
        ViewTransform {
            zoom,
            pan: Vec2::new(canvas.left() - left * zoom, canvas.top() - top * zoom),
        }
    }
}

/// Explicit Fit-All view (`F` / toolbar Fit): allows zooming down to `0.25` to show the full graph.
pub fn fit_all_view(graph: &LaidGraph, canvas: Rect) -> ViewTransform {
    let Some(bounds) = graph_bounds(graph) else {
        return ViewTransform::default();
    };
    let pad = 32.0;
    let gw = (bounds.width() + pad * 2.0).max(1.0);
    let gh = (bounds.height() + pad * 2.0).max(1.0);
    let zoom = (canvas.width() / gw)
        .min(canvas.height() / gh)
        .clamp(0.25, 2.5);
    center_world_point(bounds.center(), canvas, zoom)
}

/// Reset zoom to 100%, centered on selected -> focus card -> graph centroid.
pub fn reset_100_view(graph: &LaidGraph, selected: Option<&str>, canvas: Rect) -> ViewTransform {
    let target = selected
        .and_then(|id| graph.cards.iter().find(|c| c.id == id))
        .or_else(|| {
            graph
                .focus_card_id
                .as_deref()
                .and_then(|id| graph.cards.iter().find(|c| c.id == id))
        })
        .map(|c| c.rect.center())
        .or_else(|| graph_bounds(graph).map(|b| b.center()));
    match target {
        Some(pt) => center_world_point(pt, canvas, 1.0),
        None => ViewTransform::default(),
    }
}

/// Focus a specific card at 100% zoom (double-click on card).
pub fn focus_card_view(graph: &LaidGraph, card_id: &str, canvas: Rect) -> Option<ViewTransform> {
    let card = graph.cards.iter().find(|c| c.id == card_id)?;
    Some(center_world_point(card.rect.center(), canvas, 1.0))
}

fn center_world_point(world_pt: Pos2, canvas: Rect, zoom: f32) -> ViewTransform {
    let pan = Vec2::new(
        canvas.center().x - world_pt.x * zoom,
        canvas.center().y - world_pt.y * zoom,
    );
    ViewTransform { zoom, pan }
}

pub fn graph_bounds(graph: &LaidGraph) -> Option<Rect> {
    let mut rect: Option<Rect> = None;
    for c in &graph.cards {
        rect = Some(match rect {
            Some(r) => r.union(c.rect),
            None => c.rect,
        });
    }
    for f in &graph.group_frames {
        rect = Some(match rect {
            Some(r) => r.union(f.rect),
            None => f.rect,
        });
    }
    rect
}

pub fn neighbors(graph: &LaidGraph, card_id: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    out.insert(card_id.to_string());
    for r in &graph.routes {
        if r.from_card == card_id {
            out.insert(r.to_card.clone());
        } else if r.to_card == card_id {
            out.insert(r.from_card.clone());
        }
    }
    out
}

fn is_past_process(node: &IrNodeDto) -> bool {
    if node.kind != "process" {
        return false;
    }
    if node.display.as_ref().is_some_and(|d| d.dimmed) {
        return true;
    }
    node.props.get("live").and_then(Value::as_bool) == Some(false)
}

fn pick_focus_card(
    graph: &IrGraphDto,
    live_processes: &[&IrNodeDto],
    past_processes: &[&IrNodeDto],
    hidden_ids: &HashSet<&str>,
) -> Option<String> {
    if let Some(active) = graph.active_process_id.as_deref() {
        if !hidden_ids.contains(active) && graph.nodes.iter().any(|n| n.id == active) {
            return Some(active.to_string());
        }
    }
    if let Some(best) = live_processes
        .iter()
        .max_by(|a, b| pid_of(a).cmp(&pid_of(b)).then_with(|| a.id.cmp(&b.id)))
    {
        return Some(best.id.clone());
    }
    if let Some(best) = past_processes
        .iter()
        .filter(|n| !hidden_ids.contains(n.id.as_str()))
        .max_by(|a, b| pid_of(a).cmp(&pid_of(b)).then_with(|| a.id.cmp(&b.id)))
    {
        return Some(best.id.clone());
    }
    graph
        .nodes
        .iter()
        .find(|n| !hidden_ids.contains(n.id.as_str()))
        .map(|n| n.id.clone())
}

fn pid_of(node: &IrNodeDto) -> u64 {
    node.props.get("pid").and_then(Value::as_u64).unwrap_or(0)
}

fn lane_a_column(node: &IrNodeDto, has_live_process: bool) -> i32 {
    match node.kind.as_str() {
        "process" => {
            if has_live_process && is_past_process(node) {
                -1
            } else {
                0
            }
        }
        "thread" | "module" => 1,
        "breakpoint" | "function" | "basic_block" | "address_range" | "patch" => 2,
        "test" | "trace" | "snapshot" | "contract" | "intent" => 3,
        _ => 3,
    }
}

fn kind_sort_rank(kind: &str) -> u8 {
    match kind {
        "process" => 0,
        "module" => 1,
        "thread" => 2,
        "breakpoint" => 3,
        "function" => 4,
        "basic_block" => 5,
        "address_range" => 6,
        "patch" => 7,
        "test" => 8,
        "trace" => 9,
        "snapshot" => 10,
        "contract" => 11,
        "intent" => 12,
        _ => 20,
    }
}

fn barycenter(id: &str, adj: &HashMap<&str, Vec<&str>>, placed: &HashMap<&str, f32>) -> f32 {
    let Some(list) = adj.get(id) else {
        return f32::MAX;
    };
    let mut sum = 0.0_f32;
    let mut count = 0usize;
    for nb in list {
        if let Some(&y) = placed.get(nb) {
            sum += y;
            count += 1;
        }
    }
    if count == 0 {
        f32::MAX
    } else {
        sum / (count as f32)
    }
}

fn memory_group_key(node: &IrNodeDto) -> String {
    if let Some(group) = node
        .display
        .as_ref()
        .and_then(|d| d.group.as_deref())
        .filter(|g| !g.is_empty())
    {
        return group.to_string();
    }
    let path = node
        .props
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if path.is_empty() {
        let perms = node
            .props
            .get("perms")
            .and_then(Value::as_str)
            .unwrap_or("");
        return if perms.contains('x') {
            "jit".into()
        } else {
            "anon".into()
        };
    }
    if path.starts_with('[') && path.ends_with(']') {
        return path.to_string();
    }
    path.rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(path)
        .to_string()
}

fn mem_start(node: &IrNodeDto) -> u64 {
    node.props
        .get("start")
        .and_then(Value::as_u64)
        .unwrap_or(u64::MAX)
}

fn mem_len(node: &IrNodeDto) -> u64 {
    let start = node.props.get("start").and_then(Value::as_u64).unwrap_or(0);
    let end = node
        .props
        .get("end")
        .and_then(Value::as_u64)
        .unwrap_or(start);
    end.saturating_sub(start)
}

fn collapsed_group_display(
    key: &str,
    members: &[&IrNodeDto],
) -> (DisplayInfo, BTreeMap<String, Value>) {
    let total_bytes: u64 = members.iter().map(|m| mem_len(m)).sum();
    let mut perms_unique: Vec<String> = Vec::new();
    let mut seg_json: Vec<Value> = Vec::with_capacity(members.len());

    for m in members {
        let start = m.props.get("start").and_then(Value::as_u64).unwrap_or(0);
        let end = m.props.get("end").and_then(Value::as_u64).unwrap_or(start);
        let size = end.saturating_sub(start);
        let perms = m
            .props
            .get("perms")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string();
        if !perms_unique.contains(&perms) {
            perms_unique.push(perms.clone());
        }
        seg_json.push(json!({
            "id": m.id,
            "start": start,
            "end": end,
            "size": size,
            "perms": perms,
        }));
    }

    let perms_summary = perms_unique.join(", ");
    let display = DisplayInfo {
        title: "MEMORY".into(),
        badge: "mem".into(),
        primary: key.to_string(),
        rows: vec![
            ("segments".into(), members.len().to_string()),
            ("size".into(), format_bytes(total_bytes)),
            ("perms".into(), perms_summary.clone()),
        ],
        // The corner chip paints its chevron as a vector; the tag only carries the count.
        tag: Some(members.len().to_string()),
        group: Some(key.to_string()),
        dimmed: false,
    };

    let mut props = BTreeMap::new();
    props.insert("group".into(), Value::String(key.to_string()));
    props.insert("segments_count".into(), json!(members.len()));
    props.insert("size_bytes".into(), json!(total_bytes));
    props.insert("perms".into(), Value::String(perms_summary));
    props.insert("segments".into(), Value::Array(seg_json));

    (display, props)
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        let mib = bytes as f64 / (1024.0 * 1024.0);
        if bytes.is_multiple_of(1024 * 1024) {
            format!("{} MiB", bytes / (1024 * 1024))
        } else {
            format!("{mib:.1} MiB")
        }
    } else if bytes >= 1024 {
        let kib = bytes as f64 / 1024.0;
        if bytes.is_multiple_of(1024) {
            format!("{} KiB", bytes / 1024)
        } else {
            format!("{kib:.1} KiB")
        }
    } else {
        format!("{bytes} B")
    }
}

fn choose_port_sides(src: &CardMeta, dst: &CardMeta) -> (PortSide, PortSide) {
    if src.lane == 0 && dst.lane == 0 {
        if src.col < dst.col {
            (PortSide::Right, PortSide::Left)
        } else if src.col > dst.col {
            (PortSide::Left, PortSide::Right)
        } else {
            (PortSide::Right, PortSide::Right)
        }
    } else if src.lane == 0 && dst.lane == 1 {
        let src_side = if src.has_card_below_in_col {
            PortSide::Right
        } else {
            PortSide::Bottom
        };
        let dst_side = if dst.expanded_group_frame.is_some() && dst.expanded_segment_index > 0 {
            PortSide::Left
        } else {
            PortSide::Top
        };
        (src_side, dst_side)
    } else if src.lane == 1 && dst.lane == 0 {
        let src_side = if src.expanded_group_frame.is_some() && src.expanded_segment_index > 0 {
            PortSide::Left
        } else {
            PortSide::Top
        };
        let dst_side = if dst.has_card_below_in_col {
            PortSide::Right
        } else {
            PortSide::Bottom
        };
        (src_side, dst_side)
    } else {
        (PortSide::Top, PortSide::Top)
    }
}

fn sort_coord(side: PortSide, other_center: Pos2) -> f32 {
    match side {
        PortSide::Left | PortSide::Right => other_center.y,
        PortSide::Top | PortSide::Bottom => other_center.x,
    }
}

fn port_point(rect: Rect, side: PortSide, t: f32) -> Pos2 {
    let t = t.clamp(0.0, 1.0);
    match side {
        PortSide::Left => {
            let pad = (rect.height() * 0.22).min(18.0);
            let y = lerp(rect.top() + pad, rect.bottom() - pad, t);
            Pos2::new(rect.left(), y)
        }
        PortSide::Right => {
            let pad = (rect.height() * 0.22).min(18.0);
            let y = lerp(rect.top() + pad, rect.bottom() - pad, t);
            Pos2::new(rect.right(), y)
        }
        PortSide::Top => {
            let pad = (rect.width() * 0.18).min(24.0);
            let x = lerp(rect.left() + pad, rect.right() - pad, t);
            Pos2::new(x, rect.top())
        }
        PortSide::Bottom => {
            let pad = (rect.width() * 0.18).min(24.0);
            let x = lerp(rect.left() + pad, rect.right() - pad, t);
            Pos2::new(x, rect.bottom())
        }
    }
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn round_orthogonal_path(raw: &[Pos2], radius: f32) -> Vec<Pos2> {
    // Collapse consecutive duplicate or collinear points first.
    let mut pts: Vec<Pos2> = Vec::with_capacity(raw.len());
    for &p in raw {
        if pts
            .last()
            .is_some_and(|&prev| (prev - p).length_sq() < 0.25)
        {
            continue;
        }
        if pts.len() >= 2 {
            let a = pts[pts.len() - 2];
            let b = pts[pts.len() - 1];
            let d1 = b - a;
            let d2 = p - b;
            if (d1.x.abs() < 0.1 && d2.x.abs() < 0.1) || (d1.y.abs() < 0.1 && d2.y.abs() < 0.1) {
                pts.pop();
            }
        }
        pts.push(p);
    }
    if pts.len() <= 2 {
        return pts;
    }

    let mut out: Vec<Pos2> = Vec::with_capacity(pts.len() * 3);
    out.push(pts[0]);
    for i in 1..(pts.len() - 1) {
        let prev = pts[i - 1];
        let curr = pts[i];
        let next = pts[i + 1];
        let v1 = prev - curr;
        let v2 = next - curr;
        let len1 = v1.length();
        let len2 = v2.length();
        let r = radius.min(len1 * 0.4).min(len2 * 0.4);
        if r < 1.0 {
            out.push(curr);
            continue;
        }
        let u1 = v1 / len1;
        let u2 = v2 / len2;
        let p_in = curr + u1 * r;
        let p_out = curr + u2 * r;
        // 3-step quadratic corner arc (lies strictly inside convex hull of p_in, curr, p_out).
        out.push(p_in);
        for step in 1..=2 {
            let t = step as f32 / 3.0;
            let mt = 1.0 - t;
            let q = Pos2::new(
                mt * mt * p_in.x + 2.0 * mt * t * curr.x + t * t * p_out.x,
                mt * mt * p_in.y + 2.0 * mt * t * curr.y + t * t * p_out.y,
            );
            out.push(q);
        }
        out.push(p_out);
    }
    out.push(*pts.last().unwrap());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir_graph::feed::{IrEdgeDto, IrGraphDto};

    const LIVE_V34_JSON: &str = include_str!("fixtures/ir-live-v34.json");

    fn live_v34() -> IrGraphDto {
        serde_json::from_str(LIVE_V34_JSON).expect("fixture ir-live-v34.json must parse")
    }

    fn eval_cubic(p: &[Pos2; 4], t: f32) -> Pos2 {
        let mt = 1.0 - t;
        let mt2 = mt * mt;
        let t2 = t * t;
        Pos2::new(
            mt2 * mt * p[0].x + 3.0 * mt2 * t * p[1].x + 3.0 * mt * t2 * p[2].x + t2 * t * p[3].x,
            mt2 * mt * p[0].y + 3.0 * mt2 * t * p[1].y + 3.0 * mt * t2 * p[2].y + t2 * t * p[3].y,
        )
    }

    /// Liang-Barsky segment vs interior of AABB (shrunk slightly to avoid endpoint touches).
    fn segment_intersects_rect(a: Pos2, b: Pos2, rect: Rect) -> bool {
        let r = rect.shrink(0.5);
        if r.width() <= 0.0 || r.height() <= 0.0 {
            return false;
        }
        let dx = b.x - a.x;
        let dy = b.y - a.y;
        let mut t0 = 0.0_f32;
        let mut t1 = 1.0_f32;
        let checks = [
            (-dx, a.x - r.left()),
            (dx, r.right() - a.x),
            (-dy, a.y - r.top()),
            (dy, r.bottom() - a.y),
        ];
        for (p, q) in checks {
            if p.abs() < 1e-6 {
                if q < 0.0 {
                    return false;
                }
            } else {
                let t = q / p;
                if p < 0.0 {
                    if t > t1 {
                        return false;
                    }
                    t0 = t0.max(t);
                } else {
                    if t < t0 {
                        return false;
                    }
                    t1 = t1.min(t);
                }
            }
        }
        t0 <= t1
    }

    fn assert_no_route_crosses_non_endpoint_card(laid: &LaidGraph) {
        for route in &laid.routes {
            let segments: Vec<(Pos2, Pos2)> = match &route.geometry {
                RouteGeometry::Bezier(pts) => {
                    let steps = 24;
                    let mut segs = Vec::with_capacity(steps);
                    let mut prev = pts[0];
                    for i in 1..=steps {
                        let cur = eval_cubic(pts, i as f32 / steps as f32);
                        segs.push((prev, cur));
                        prev = cur;
                    }
                    segs
                }
                RouteGeometry::Polyline(pts) => pts.windows(2).map(|w| (w[0], w[1])).collect(),
            };

            for card in &laid.cards {
                if card.id == route.from_card || card.id == route.to_card {
                    continue;
                }
                for &(a, b) in &segments {
                    assert!(
                        !segment_intersects_rect(a, b, card.rect),
                        "route {} ({} -> {}) intersects non-endpoint card {} ({:?}) via ({:?} -> {:?})",
                        route.id,
                        route.from_card,
                        route.to_card,
                        card.id,
                        card.rect,
                        a,
                        b
                    );
                }
            }
        }
    }

    #[test]
    fn live_v34_bbox_within_1000x650() {
        let graph = live_v34();
        let expanded = HashSet::new();
        let laid = layout_graph(
            &graph,
            &LayoutOptions {
                expanded_groups: &expanded,
                show_past_processes: false,
                show_derived_edges: true,
            },
        );
        let bounds = graph_bounds(&laid).expect("non-empty bounds");
        assert!(
            bounds.width() <= 1000.0,
            "width {} exceeds 1000",
            bounds.width()
        );
        assert!(
            bounds.height() <= 650.0,
            "height {} exceeds 650",
            bounds.height()
        );
    }

    #[test]
    fn live_v34_max_four_memory_groups_per_row() {
        let graph = live_v34();
        let expanded = HashSet::new();
        let laid = layout_graph(
            &graph,
            &LayoutOptions {
                expanded_groups: &expanded,
                show_past_processes: false,
                show_derived_edges: true,
            },
        );
        let mut by_row_y: BTreeMap<i32, usize> = BTreeMap::new();
        for card in &laid.cards {
            if card.class == "memory" {
                *by_row_y.entry(card.rect.top().round() as i32).or_default() += 1;
            }
        }
        assert_eq!(by_row_y.len(), 2, "5 memory groups should wrap into 2 rows");
        for (&row_y, &count) in &by_row_y {
            assert!(
                count <= 4,
                "memory row at y={row_y} has {count} groups (> 4)"
            );
        }
    }

    #[test]
    fn live_v34_focus_card_is_live_process_and_hides_past_processes() {
        let graph = live_v34();
        let expanded = HashSet::new();
        let laid = layout_graph(
            &graph,
            &LayoutOptions {
                expanded_groups: &expanded,
                show_past_processes: false,
                show_derived_edges: true,
            },
        );
        assert_eq!(laid.focus_card_id.as_deref(), Some("process:40"));
        assert_eq!(laid.hidden_past_processes, 2);
        assert!(!laid.cards.iter().any(|c| c.id == "process:34"));
        assert!(!laid.cards.iter().any(|c| c.id == "process:36"));

        let laid_with_past = layout_graph(
            &graph,
            &LayoutOptions {
                expanded_groups: &expanded,
                show_past_processes: true,
                show_derived_edges: true,
            },
        );
        assert_eq!(laid_with_past.hidden_past_processes, 2);
        let p34 = laid_with_past
            .cards
            .iter()
            .find(|c| c.id == "process:34")
            .expect("process:34 shown");
        let p40 = laid_with_past
            .cards
            .iter()
            .find(|c| c.id == "process:40")
            .expect("process:40 shown");
        assert!(p34.dimmed);
        assert!(p34.rect.right() < p40.rect.left());
    }

    #[test]
    fn no_route_intersects_non_endpoint_card_across_modes() {
        let mut graph = live_v34();
        // Also add a derived `within` edge like PR A emits (breakpoint -> ld-linux r-xp).
        graph.edges.push(IrEdgeDto {
            id: "within:breakpoint:0x7a4a7390cb70->memory_region:0x7a4a738f3000-0x7a4a73919000"
                .into(),
            kind: "within".into(),
            from: "breakpoint:0x7a4a7390cb70".into(),
            to: "memory_region:0x7a4a738f3000-0x7a4a73919000".into(),
            flow: "memory".into(),
            derived: true,
        });

        let empty = HashSet::new();
        let collapsed = layout_graph(
            &graph,
            &LayoutOptions {
                expanded_groups: &empty,
                show_past_processes: false,
                show_derived_edges: true,
            },
        );
        assert_no_route_crosses_non_endpoint_card(&collapsed);

        let with_past = layout_graph(
            &graph,
            &LayoutOptions {
                expanded_groups: &empty,
                show_past_processes: true,
                show_derived_edges: true,
            },
        );
        assert_no_route_crosses_non_endpoint_card(&with_past);

        let mut expanded_set = HashSet::new();
        expanded_set.insert("hello".to_string());
        expanded_set.insert("ld-linux-x86-64.so.2".to_string());
        let expanded = layout_graph(
            &graph,
            &LayoutOptions {
                expanded_groups: &expanded_set,
                show_past_processes: false,
                show_derived_edges: true,
            },
        );
        assert_eq!(expanded.group_frames.len(), 2);
        assert_no_route_crosses_non_endpoint_card(&expanded);

        let without_derived = layout_graph(
            &graph,
            &LayoutOptions {
                expanded_groups: &empty,
                show_past_processes: false,
                show_derived_edges: false,
            },
        );
        assert!(collapsed.routes.iter().any(|r| r.derived));
        assert!(without_derived.routes.iter().all(|r| !r.derived));
        assert_eq!(without_derived.cards.len(), collapsed.cards.len());
    }

    #[test]
    fn initial_view_opens_at_least_85_percent() {
        let graph = live_v34();
        let expanded = HashSet::new();
        let laid = layout_graph(
            &graph,
            &LayoutOptions {
                expanded_groups: &expanded,
                show_past_processes: false,
                show_derived_edges: true,
            },
        );

        let small_canvas = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 420.0));
        let xf_small = initial_view(&laid, small_canvas);
        assert!((xf_small.zoom - 0.85).abs() < 1e-4);

        let large_canvas = Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 900.0));
        let xf_large = initial_view(&laid, large_canvas);
        assert!(xf_large.zoom >= 0.85 && xf_large.zoom <= 1.0);

        let fit_small = fit_all_view(&laid, small_canvas);
        assert!(fit_small.zoom < 0.85 && fit_small.zoom >= 0.25);
    }

    #[test]
    fn initial_view_of_a_large_graph_opens_at_its_top_left_with_the_focus_card_whole() {
        // #993 M3: centring the focus card opened mid-graph, with the cards above and to
        // the left of it cut in half by the canvas edges.
        let card = |id: &str, x: f32, y: f32| LaidCard {
            id: id.into(),
            kind: CardKind::Node,
            class: "logic".into(),
            display: Default::default(),
            rect: Rect::from_min_size(Pos2::new(x, y), Vec2::new(200.0, 90.0)),
            expand_rect: None,
            dimmed: false,
            raw_node_id: None,
            props: BTreeMap::new(),
        };
        let mut cards = Vec::new();
        for row in 0..6 {
            for col in 0..5 {
                cards.push(card(
                    &format!("c{row}{col}"),
                    col as f32 * 260.0,
                    row as f32 * 140.0,
                ));
            }
        }
        for focus in ["c00", "c22", "c31", "c54", "c43"] {
            let graph = LaidGraph {
                focus_card_id: Some(focus.into()),
                cards: cards.clone(),
                ..Default::default()
            };
            for size in [
                Vec2::new(640.0, 300.0),
                Vec2::new(520.0, 420.0),
                Vec2::new(900.0, 260.0),
            ] {
                let canvas = Rect::from_min_size(Pos2::new(10.0, 20.0), size);
                let xf = initial_view(&graph, canvas);
                assert!(
                    (xf.zoom - 0.85).abs() < 1e-4,
                    "{size:?}: graph should not fit"
                );
                let to_screen = |r: Rect| {
                    Rect::from_min_max(
                        (r.min.to_vec2() * xf.zoom + xf.pan).to_pos2(),
                        (r.max.to_vec2() * xf.zoom + xf.pan).to_pos2(),
                    )
                };
                let f = to_screen(graph.cards.iter().find(|c| c.id == focus).unwrap().rect);
                assert!(
                    canvas.expand(0.5).contains_rect(f),
                    "{focus} {size:?}: focus card {f:?} cut by canvas {canvas:?}"
                );
                for c in &graph.cards {
                    let r = to_screen(c.rect);
                    let in_x = r.right() > canvas.left() && r.left() < canvas.right();
                    let in_y = r.bottom() > canvas.top() && r.top() < canvas.bottom();
                    assert!(
                        !(in_x && r.top() < canvas.top() - 0.5 && r.bottom() > canvas.top() + 0.5),
                        "{focus} {size:?}: {} cut at the top edge: {r:?}",
                        c.id
                    );
                    assert!(
                        !(in_y
                            && r.left() < canvas.left() - 0.5
                            && r.right() > canvas.left() + 0.5),
                        "{focus} {size:?}: {} cut at the left edge: {r:?}",
                        c.id
                    );
                }
            }
        }
    }
}
