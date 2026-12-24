//! Filesystem tree arena: a flat `Vec<FsNode>` with indices. The scanner fills
//! an append-only arena of [`ScanNode`]s; [`FsTree::from_arena`] builds a
//! snapshot from it at any moment, including mid-scan. Arena indices are stable,
//! so a snapshot's `NodeId`s stay valid in later snapshots.

use std::path::Path;
use std::sync::Arc;

pub const DIR_ENTRY_SIZE: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub usize);

/// A node of the shared scan arena. Invariants: root has index 0 and is added
/// first; a parent is added before its children, so `parent` is always less
/// than the node's own index (0 for the root).
#[derive(Debug, Clone)]
pub struct ScanNode {
    pub name: Arc<str>,
    pub path: Arc<Path>,
    /// File length; ignored for directories.
    pub size: u64,
    pub is_dir: bool,
    pub parent: usize,
}

#[derive(Debug, Clone)]
pub struct FsNode {
    pub name: Arc<str>,
    pub path: Arc<Path>,
    /// For folders, the subtree aggregate (including their own 4096).
    pub size: u64,
    pub is_dir: bool,
    /// File count in this node's subtree.
    pub files: u64,
    /// Sorted by `size` descending.
    pub children: Vec<NodeId>,
}

#[derive(Debug, Clone)]
pub struct FsTree {
    pub nodes: Vec<FsNode>,
    pub root: NodeId,
}

impl FsTree {
    /// Builds a snapshot from a possibly partial arena, which must not be empty.
    pub fn from_arena(arena: &[ScanNode]) -> FsTree {
        assert!(!arena.is_empty(), "the arena always contains the root");

        // Reverse pass: a child is always right of its parent, so all
        // contributions are in by the time sizes[parent] is read.
        let mut sizes: Vec<u64> = arena
            .iter()
            .map(|n| if n.is_dir { DIR_ENTRY_SIZE } else { n.size })
            .collect();
        for i in (1..arena.len()).rev() {
            sizes[arena[i].parent] += sizes[i];
        }

        let mut files: Vec<u64> = arena.iter().map(|n| if n.is_dir { 0 } else { 1 }).collect();
        for i in (1..arena.len()).rev() {
            files[arena[i].parent] += files[i];
        }

        let mut children: Vec<Vec<NodeId>> = vec![Vec::new(); arena.len()];
        for (i, node) in arena.iter().enumerate().skip(1) {
            children[node.parent].push(NodeId(i));
        }
        for kids in &mut children {
            kids.sort_by(|a, b| sizes[b.0].cmp(&sizes[a.0]));
        }

        let nodes = arena
            .iter()
            .zip(sizes)
            .zip(files)
            .zip(children)
            .map(|(((scan, size), files), kids)| FsNode {
                name: scan.name.clone(),
                path: scan.path.clone(),
                size,
                is_dir: scan.is_dir,
                files,
                children: kids,
            })
            .collect();
        FsTree {
            nodes,
            root: NodeId(0),
        }
    }

    pub fn node(&self, id: NodeId) -> &FsNode {
        &self.nodes[id.0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(parent: usize, name: &str, size: u64) -> ScanNode {
        ScanNode {
            name: name.into(),
            path: Path::new(&format!("/test/{name}")).into(),
            size,
            is_dir: false,
            parent,
        }
    }

    fn dir(parent: usize, name: &str) -> ScanNode {
        ScanNode {
            name: name.into(),
            path: Path::new(&format!("/test/{name}")).into(),
            size: 0,
            is_dir: true,
            parent,
        }
    }

    #[test]
    #[should_panic(expected = "the arena always contains the root")]
    fn empty_arena_panics() {
        FsTree::from_arena(&[]);
    }

    #[test]
    fn directory_size_aggregates_children() {
        let tree = FsTree::from_arena(&[
            dir(0, "root"),
            file(0, "a", 100),
            file(0, "b", 200),
            file(0, "c", 300),
        ]);
        assert_eq!(tree.node(tree.root).size, DIR_ENTRY_SIZE + 600);
    }

    #[test]
    fn children_sorted_descending_by_size() {
        let tree = FsTree::from_arena(&[
            dir(0, "root"),
            file(0, "small", 100),
            file(0, "big", 300),
            file(0, "mid", 200),
        ]);
        let sizes: Vec<u64> = tree
            .node(tree.root)
            .children
            .iter()
            .map(|&id| tree.node(id).size)
            .collect();
        assert_eq!(sizes, vec![300, 200, 100]);
    }

    #[test]
    fn nested_directories_aggregate_to_root() {
        let tree = FsTree::from_arena(&[
            dir(0, "root"),
            dir(0, "sub"),
            file(1, "a", 500),
            file(0, "b", 50),
        ]);
        let root = tree.node(tree.root);
        assert_eq!(root.size, DIR_ENTRY_SIZE + (DIR_ENTRY_SIZE + 500) + 50);
        let first = tree.node(root.children[0]);
        assert!(first.is_dir);
        assert_eq!(first.size, DIR_ENTRY_SIZE + 500);
    }

    #[test]
    fn file_count_aggregates_to_root() {
        let tree = FsTree::from_arena(&[
            dir(0, "root"),
            dir(0, "sub"),
            file(1, "a", 500),
            file(0, "b", 50),
        ]);
        assert_eq!(tree.node(tree.root).files, 2);
        assert_eq!(tree.node(NodeId(1)).files, 1);
        assert_eq!(tree.node(NodeId(2)).files, 1);
    }

    #[test]
    fn empty_directory_has_entry_size() {
        let tree = FsTree::from_arena(&[dir(0, "root")]);
        assert_eq!(tree.node(tree.root).size, DIR_ENTRY_SIZE);
        assert!(tree.node(tree.root).children.is_empty());
    }

    #[test]
    fn interleaved_appends_resolve_to_same_tree() {
        let tree = FsTree::from_arena(&[
            dir(0, "root"),
            dir(0, "sub1"),
            dir(0, "sub2"),
            file(2, "in2", 700),
            file(1, "in1", 40),
            file(0, "top", 5),
        ]);
        let root = tree.node(tree.root);
        assert_eq!(
            root.size,
            DIR_ENTRY_SIZE + (DIR_ENTRY_SIZE + 40) + (DIR_ENTRY_SIZE + 700) + 5
        );
        let names: Vec<&str> = root
            .children
            .iter()
            .map(|&id| tree.node(id).name.as_ref())
            .collect();
        assert_eq!(names, vec!["sub2", "sub1", "top"]);
    }

    #[test]
    fn partial_arena_is_a_valid_snapshot() {
        let mut arena = vec![dir(0, "root"), dir(0, "sub"), file(0, "top", 10)];
        let partial = FsTree::from_arena(&arena);
        assert_eq!(partial.node(partial.root).size, DIR_ENTRY_SIZE * 2 + 10);
        let sub_id = partial.node(partial.root).children[0];
        assert_eq!(partial.node(sub_id).name.as_ref(), "sub");

        arena.push(file(1, "late", 999));
        let full = FsTree::from_arena(&arena);
        assert_eq!(full.node(sub_id).name.as_ref(), "sub");
        assert_eq!(full.node(sub_id).size, DIR_ENTRY_SIZE + 999);
        assert_eq!(full.node(sub_id).children.len(), 1);
    }
}
