use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::{LinkKind, NoteFormat};
use crate::vault::VaultIndex;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphNode {
    pub id: usize,
    pub path: PathBuf,
    pub title: String,
    pub format: NoteFormat,
    pub tags: Vec<String>,
    pub open_todo_count: usize,
    pub in_degree: usize,
    pub out_degree: usize,
}

impl GraphNode {
    pub fn degree(&self) -> usize {
        self.in_degree + self.out_degree
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphEdge {
    pub source: usize,
    pub target: usize,
    pub kind: LinkKind,
}

#[derive(Debug, Clone, Default)]
pub struct GraphFilter {
    pub include_orphans: bool,
    pub include_markdown: bool,
    pub tag: Option<String>,
    pub search: String,
    pub only_with_todos: bool,
}

impl GraphFilter {
    pub fn all() -> Self {
        Self {
            include_orphans: true,
            include_markdown: true,
            tag: None,
            search: String::new(),
            only_with_todos: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct KnowledgeGraph {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    path_to_id: HashMap<PathBuf, usize>,
}

impl KnowledgeGraph {
    pub fn node_id(&self, path: &Path) -> Option<usize> {
        self.path_to_id.get(path).copied()
    }

    pub fn neighbors(&self, node_id: usize) -> HashSet<usize> {
        let mut set = HashSet::new();
        for edge in &self.edges {
            if edge.source == node_id {
                set.insert(edge.target);
            } else if edge.target == node_id {
                set.insert(edge.source);
            }
        }
        set
    }
}

pub fn build_graph(vault: &VaultIndex, filter: &GraphFilter) -> KnowledgeGraph {
    let mut raw_nodes = Vec::new();
    let mut raw_path_to_idx: HashMap<PathBuf, usize> = HashMap::new();
    let search_lower = filter.search.trim().to_ascii_lowercase();

    for doc in vault.documents() {
        if !filter.include_markdown && doc.format == NoteFormat::Markdown {
            continue;
        }
        let all_tags = doc.all_tags();
        if let Some(tag_filter) = &filter.tag
            && !all_tags
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case(tag_filter))
        {
            continue;
        }
        let open_todo_count = doc
            .headings
            .iter()
            .filter(|h| h.todo_state.is_some() && !h.todo_is_done)
            .count();
        if filter.only_with_todos && open_todo_count == 0 {
            continue;
        }
        if !search_lower.is_empty()
            && !doc.title.to_ascii_lowercase().contains(&search_lower)
            && !all_tags
                .iter()
                .any(|tag| tag.to_ascii_lowercase().contains(&search_lower))
        {
            continue;
        }

        let idx = raw_nodes.len();
        raw_path_to_idx.insert(doc.path.clone(), idx);
        raw_nodes.push(GraphNode {
            id: idx,
            path: doc.path.clone(),
            title: doc.title.clone(),
            format: doc.format,
            tags: all_tags,
            open_todo_count,
            in_degree: 0,
            out_degree: 0,
        });
    }

    let mut edges = Vec::new();
    let mut seen_edges: HashSet<(usize, usize)> = HashSet::new();

    for node in &raw_nodes {
        for outgoing in vault.outgoing_links_for(&node.path) {
            let Some(resolved) = &outgoing.resolved else {
                continue;
            };
            let Some(&target_idx) = raw_path_to_idx.get(&resolved.path) else {
                continue;
            };
            if target_idx == node.id {
                continue;
            }
            if seen_edges.insert((node.id, target_idx)) {
                edges.push(GraphEdge {
                    source: node.id,
                    target: target_idx,
                    kind: outgoing.link.kind,
                });
            }
        }
    }

    for edge in &edges {
        raw_nodes[edge.source].out_degree += 1;
        raw_nodes[edge.target].in_degree += 1;
    }

    if !filter.include_orphans {
        let mut remap: HashMap<usize, usize> = HashMap::new();
        let mut kept_nodes = Vec::new();
        let mut kept_path_to_id = HashMap::new();

        for mut node in raw_nodes {
            if node.degree() == 0 {
                continue;
            }
            let new_id = kept_nodes.len();
            remap.insert(node.id, new_id);
            node.id = new_id;
            kept_path_to_id.insert(node.path.clone(), new_id);
            kept_nodes.push(node);
        }

        let kept_edges: Vec<GraphEdge> = edges
            .into_iter()
            .filter_map(|edge| {
                Some(GraphEdge {
                    source: *remap.get(&edge.source)?,
                    target: *remap.get(&edge.target)?,
                    kind: edge.kind,
                })
            })
            .collect();

        return KnowledgeGraph {
            nodes: kept_nodes,
            edges: kept_edges,
            path_to_id: kept_path_to_id,
        };
    }

    KnowledgeGraph {
        nodes: raw_nodes,
        edges,
        path_to_id: raw_path_to_idx,
    }
}

pub fn local_subgraph(
    full_graph: &KnowledgeGraph,
    center_path: &Path,
    max_hops: usize,
) -> KnowledgeGraph {
    let Some(center_id) = full_graph.node_id(center_path) else {
        return KnowledgeGraph::default();
    };

    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); full_graph.nodes.len()];
    for edge in &full_graph.edges {
        adjacency[edge.source].push(edge.target);
        adjacency[edge.target].push(edge.source);
    }

    let mut visited: HashSet<usize> = HashSet::new();
    let mut queue: VecDeque<(usize, usize)> = VecDeque::new();
    visited.insert(center_id);
    queue.push_back((center_id, 0));

    while let Some((current, depth)) = queue.pop_front() {
        if depth >= max_hops {
            continue;
        }
        for &neighbor in &adjacency[current] {
            if visited.insert(neighbor) {
                queue.push_back((neighbor, depth + 1));
            }
        }
    }

    let mut ordered_ids: Vec<usize> = visited.into_iter().collect();
    ordered_ids.sort_unstable();

    let mut remap = HashMap::new();
    let mut nodes = Vec::with_capacity(ordered_ids.len());
    let mut path_to_id = HashMap::new();
    for (new_id, old_id) in ordered_ids.into_iter().enumerate() {
        let mut node = full_graph.nodes[old_id].clone();
        node.id = new_id;
        node.in_degree = 0;
        node.out_degree = 0;
        remap.insert(old_id, new_id);
        path_to_id.insert(node.path.clone(), new_id);
        nodes.push(node);
    }

    let mut edges = Vec::new();
    for edge in &full_graph.edges {
        if let (Some(&source), Some(&target)) =
            (remap.get(&edge.source), remap.get(&edge.target))
        {
            nodes[source].out_degree += 1;
            nodes[target].in_degree += 1;
            edges.push(GraphEdge {
                source,
                target,
                kind: edge.kind,
            });
        }
    }

    KnowledgeGraph {
        nodes,
        edges,
        path_to_id,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LayoutConfig {
    pub repulsion: f32,
    pub spring_length: f32,
    pub spring_strength: f32,
    pub center_gravity: f32,
    pub damping: f32,
    pub max_speed: f32,
    pub settle_threshold: f32,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            repulsion: 5500.0,
            spring_length: 110.0,
            spring_strength: 0.045,
            center_gravity: 0.012,
            damping: 0.84,
            max_speed: 24.0,
            settle_threshold: 0.08,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ForceLayout {
    pub positions: Vec<(f32, f32)>,
    velocities: Vec<(f32, f32)>,
    pinned: HashSet<usize>,
    pub config: LayoutConfig,
    pub settled: bool,
}

impl ForceLayout {
    pub fn initialize(node_count: usize, config: LayoutConfig) -> Self {
        let mut positions = Vec::with_capacity(node_count);
        let radius = 120.0 + (node_count as f32).sqrt() * 28.0;
        let golden_angle = std::f32::consts::PI * (3.0 - 5.0_f32.sqrt());
        for idx in 0..node_count {
            let frac = if node_count <= 1 {
                0.0
            } else {
                ((idx as f32 + 0.5) / node_count as f32).sqrt()
            };
            let angle = idx as f32 * golden_angle;
            positions.push((radius * frac * angle.cos(), radius * frac * angle.sin()));
        }
        Self {
            positions,
            velocities: vec![(0.0, 0.0); node_count],
            pinned: HashSet::new(),
            config,
            settled: node_count <= 1,
        }
    }

    pub fn pin_node(&mut self, index: usize, x: f32, y: f32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let Some(position) = self.positions.get_mut(index) else {
            return;
        };
        *position = (x, y);
        if let Some(vel) = self.velocities.get_mut(index) {
            *vel = (0.0, 0.0);
        }
        self.pinned.insert(index);
        self.settled = false;
    }

    pub fn unpin_node(&mut self, index: usize) {
        self.pinned.remove(&index);
        self.settled = false;
    }

    pub fn reheat(&mut self) {
        self.settled = self.positions.len() <= 1;
    }

    /// Advances the Fruchterman-Reingold force simulation by one step.
    /// Returns the total kinetic energy (mean displacement) for settle detection.
    pub fn step(&mut self, edges: &[GraphEdge]) -> f32 {
        for (position, velocity) in self.positions.iter_mut().zip(&mut self.velocities) {
            if !position.0.is_finite() || !position.1.is_finite() {
                *position = (0.0, 0.0);
                *velocity = (0.0, 0.0);
            }
        }
        let count = self.positions.len();
        if count <= 1 {
            self.settled = true;
            return 0.0;
        }

        let mut forces = vec![(0.0_f32, 0.0_f32); count];

        // Pairwise repulsion (exact for typical vaults, clamped distance to avoid singularities).
        for i in 0..count {
            let (xi, yi) = self.positions[i];
            for j in (i + 1)..count {
                let (xj, yj) = self.positions[j];
                let dx = xi - xj;
                let dy = yi - yj;
                let dist_sq = (dx * dx + dy * dy).max(16.0);
                let dist = dist_sq.sqrt();
                let force = self.config.repulsion / dist_sq;
                let fx = (dx / dist) * force;
                let fy = (dy / dist) * force;
                forces[i].0 += fx;
                forces[i].1 += fy;
                forces[j].0 -= fx;
                forces[j].1 -= fy;
            }
        }

        // Spring attraction along edges.
        for edge in edges {
            if edge.source >= count || edge.target >= count {
                continue;
            }
            let (x1, y1) = self.positions[edge.source];
            let (x2, y2) = self.positions[edge.target];
            let dx = x2 - x1;
            let dy = y2 - y1;
            let dist = (dx * dx + dy * dy).sqrt().max(1.0);
            let displacement = dist - self.config.spring_length;
            let force = displacement * self.config.spring_strength;
            let fx = (dx / dist) * force;
            let fy = (dy / dist) * force;
            forces[edge.source].0 += fx;
            forces[edge.source].1 += fy;
            forces[edge.target].0 -= fx;
            forces[edge.target].1 -= fy;
        }

        // Gentle gravity toward origin + velocity integration with damping.
        let mut total_motion = 0.0_f32;
        for i in 0..count {
            if self.pinned.contains(&i) {
                continue;
            }
            let (x, y) = self.positions[i];
            let fx = forces[i].0 - x * self.config.center_gravity;
            let fy = forces[i].1 - y * self.config.center_gravity;

            let mut vx = (self.velocities[i].0 + fx * 0.25) * self.config.damping;
            let mut vy = (self.velocities[i].1 + fy * 0.25) * self.config.damping;
            let speed = (vx * vx + vy * vy).sqrt();
            if speed > self.config.max_speed {
                let scale = self.config.max_speed / speed;
                vx *= scale;
                vy *= scale;
            }
            self.velocities[i] = (vx, vy);
            self.positions[i] = (x + vx, y + vy);
            total_motion += speed;
        }

        let mean_motion = total_motion / count as f32;
        self.settled = mean_motion < self.config.settle_threshold;
        mean_motion
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_coincident_nodes_keep_finite_positions() {
        let mut layout = ForceLayout::initialize(0, LayoutConfig::default());
        assert_eq!(layout.step(&[]), 0.0);
        assert!(layout.settled);

        let mut layout = ForceLayout::initialize(3, LayoutConfig::default());
        layout.positions.fill((0.0, 0.0));
        layout.pin_node(0, f32::NAN, f32::INFINITY);
        assert!(!layout.pinned.contains(&0));
        layout.positions[2].0 = f32::NAN;
        let edge = GraphEdge {
            source: 0,
            target: 1,
            kind: LinkKind::Wiki,
        };
        assert!(layout.step(&[edge]).is_finite());
        assert!(layout.positions.iter().all(|(x, y)| x.is_finite() && y.is_finite()));
    }

    #[test]
    fn scans_deep_vault_and_traverses_large_local_graph() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut directory = root.path().to_path_buf();
        for _ in 0..64 {
            directory.push("d");
            std::fs::create_dir(&directory)?;
        }
        for index in 0..1100 {
            std::fs::write(
                directory.join(format!("note{index}.org")),
                format!("#+TITLE: note{index}\n[[note{}]]\n", index + 1),
            )?;
        }
        let vault = VaultIndex::scan_directory(root.path());
        let graph = build_graph(&vault, &GraphFilter::all());
        assert_eq!(graph.nodes.len(), 1100);
        assert_eq!(graph.edges.len(), 1099);
        let local = local_subgraph(&graph, &directory.join("note0.org"), 1100);
        assert_eq!(local.nodes.len(), graph.nodes.len());
        Ok(())
    }

    #[test]
    fn builds_global_and_local_graphs_and_settles_layout() {
        let mut vault = VaultIndex::new(PathBuf::from("/vault"));
        vault.upsert_document(PathBuf::from("/vault/a.org"), "#+TITLE: A\n[[B]]\n");
        vault.upsert_document(PathBuf::from("/vault/b.org"), "#+TITLE: B\n[[C]]\n");
        vault.upsert_document(PathBuf::from("/vault/c.org"), "#+TITLE: C\n");
        vault.upsert_document(PathBuf::from("/vault/orphan.org"), "#+TITLE: Orphan\n");

        let full = build_graph(&vault, &GraphFilter::all());
        assert_eq!(full.nodes.len(), 4);
        assert_eq!(full.edges.len(), 2);

        let no_orphans = build_graph(
            &vault,
            &GraphFilter {
                include_orphans: false,
                ..GraphFilter::all()
            },
        );
        assert_eq!(no_orphans.nodes.len(), 3);

        let local = local_subgraph(&full, Path::new("/vault/a.org"), 1);
        assert_eq!(local.nodes.len(), 2);

        let mut layout = ForceLayout::initialize(full.nodes.len(), LayoutConfig::default());
        for _ in 0..250 {
            layout.step(&full.edges);
            if layout.settled {
                break;
            }
        }
        assert!(layout.settled);
    }
}
