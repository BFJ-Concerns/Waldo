//! The order a window's elements are read in, and which of them are listed.
//!
//! A browser's tree holds far more than its window shows: its closed menus,
//! its hidden panels and every page in a background tab, much of it nearer
//! the root than the page being read. So what an application marks as
//! showing is read first, and is listed before the rest.

use std::{
    collections::{BTreeSet, VecDeque},
    ops::ControlFlow,
};

use waldo_protocol::ProtocolError;

use crate::{ObjectKey, RawNode};

/// How many elements a snapshot lists, and how many a walk reads before it
/// leaves hidden ones unread.
pub(crate) const MAX_NODES: usize = 256;
/// How many elements a walk reads where the window shows that many.
pub(crate) const MAX_READS: usize = 1024;

/// What applications name the action that does what a click on an element
/// does, where the element takes the click itself. It is all that tells an
/// element of a page that only listens for a click from plain text. Browsers
/// also list `clickAncestor` on whatever lies within such an element, and
/// Chromium `doDefault` and `showContextMenu` on nearly everything.
const CLICKS: [&str; 10] = [
    "activate", "check", "click", "jump", "open", "press", "select", "switch", "toggle", "uncheck",
];

/// How soon a walk reads the children of a node, soonest first.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Reach {
    /// The children of a node that is showing.
    Showing,
    /// What a drop-down that has focus holds. It is the one being chosen
    /// from, and Chromium lists its choices as hidden even once it is open.
    FocusedChoices,
    /// What any other closed drop-down holds.
    Choices,
    /// The children of a node that is not showing.
    Hidden,
}

impl Reach {
    const ALL: [Self; 4] = [
        Self::Showing,
        Self::FocusedChoices,
        Self::Choices,
        Self::Hidden,
    ];

    /// How soon to read the children of a node in the given AT-SPI states.
    pub(crate) fn of_children(has: impl Fn(&str) -> bool) -> Self {
        if !has("showing") {
            Self::Hidden
        } else if has("expandable") && has("focused") {
            Self::FocusedChoices
        } else if has("expandable") && !has("expanded") {
            Self::Choices
        } else {
            Self::Showing
        }
    }

    /// How many nodes may have been read before one waiting here is left.
    fn limit(self) -> usize {
        match self {
            Self::Showing | Self::FocusedChoices => MAX_READS,
            Self::Choices | Self::Hidden => MAX_NODES,
        }
    }
}

/// What a walk left out of a window's tree.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct LeftOut {
    /// Children of nodes that are showing.
    pub(crate) showing: bool,
    /// Children of closed drop-downs and of hidden nodes.
    pub(crate) hidden: bool,
}

impl LeftOut {
    pub(crate) fn nothing(self) -> bool {
        !self.showing && !self.hidden
    }

    fn note(&mut self, reach: Reach) {
        match reach {
            Reach::Showing => self.showing = true,
            Reach::FocusedChoices | Reach::Choices | Reach::Hidden => self.hidden = true,
        }
    }
}

/// A node waiting in a walk, by its key, with what reading it gave once it has
/// been read.
type Waiting<K, N> = (K, Option<Option<N>>);

/// Visits a tree from its prefetched root, reading the later nodes with
/// `read`: breadth-first through what is showing, then through what is not.
/// `children` gives a node's children and how soon they are read. Neither
/// the visits nor the nodes waiting to be read grow past [`MAX_READS`], and
/// nothing hidden is read once [`MAX_NODES`] have been, save the choices of a
/// drop-down that has focus. Returns what was left
/// out, or, where `visit` breaks the walk off, what had been by then.
/// `read` is given up to `at_once` nodes that are next in one queue, and
/// answers for each in turn. The visits are the same however many that is.
/// A node `read` reports gone is skipped: an element that vanished mid-walk
/// is simply no longer there. Any other read failure ends the walk as an
/// error.
pub(crate) fn walk<K: Clone, N>(
    root: K,
    root_node: N,
    mut at_once: usize,
    mut read: impl FnMut(&[K]) -> Result<Vec<Option<N>>, ProtocolError>,
    children: impl Fn(&N) -> (Reach, &[K]),
    mut visit: impl FnMut(K, N, Reach) -> ControlFlow<()>,
) -> Result<LeftOut, ProtocolError> {
    let mut waiting: [VecDeque<Waiting<K, N>>; 4] = Default::default();
    let mut left_out = LeftOut::default();
    let mut admitted = 1;
    let mut next = Some((root, root_node, Reach::Showing));
    loop {
        if let Some((key, node, reach)) = next.take() {
            let (below, found) = children(&node);
            // The menu a drop-down keeps its choices in is hidden too.
            let below = match reach {
                Reach::FocusedChoices | Reach::Choices => reach,
                Reach::Showing | Reach::Hidden => below,
            };
            let queue = &mut waiting[below as usize];
            let room = below.limit().saturating_sub(admitted + queue.len());
            if found.len() > room {
                left_out.note(below);
            }
            queue.extend(found.iter().take(room).map(|key| (key.clone(), None)));
            if visit(key, node, reach).is_break() {
                return Ok(left_out);
            }
        }
        let Some(reach) = Reach::ALL
            .into_iter()
            .find(|reach| !waiting[*reach as usize].is_empty())
        else {
            return Ok(left_out);
        };
        if admitted >= reach.limit() {
            left_out.note(reach);
            waiting[reach as usize].clear();
            continue;
        }
        let queue = &mut waiting[reach as usize];
        if let Some((_, None)) = queue.front() {
            let many = at_once.min(reach.limit() - admitted).min(queue.len());
            let keys: Vec<K> = queue
                .iter()
                .take(many)
                .map(|(key, _)| key.clone())
                .collect();
            let nodes = match read(&keys) {
                // What shows beneath one hidden node can use up the room for
                // those after it, so one that cannot be read fails the walk
                // only where the walk comes to it.
                Err(_) if reach == Reach::Hidden && many > 1 => {
                    at_once = 1;
                    read(&keys[..1])?
                }
                nodes => nodes?,
            };
            for ((_, read), node) in queue.iter_mut().zip(nodes) {
                *read = Some(node);
            }
        }
        let (key, node) = queue.pop_front().expect("a queue found to hold a node");
        admitted += 1;
        next = node.flatten().map(|node| (key, node, reach));
    }
}

/// The nodes of a walk that a snapshot lists, in the order they were read:
/// all of them up to [`MAX_NODES`], and otherwise first the choices of a
/// drop-down that has focus, then the rest an agent can act on, then the words
/// that say what those are, then the rest that tell it something. Returns with
/// them whether any was dropped.
pub(crate) fn most_useful(
    mut visited: Vec<(ObjectKey, RawNode, Reach)>,
) -> (Vec<(ObjectKey, RawNode)>, bool) {
    let dropped = visited.len() > MAX_NODES;
    if dropped {
        let labels = labels(&visited);
        let mut ranked: Vec<_> = visited
            .iter()
            .enumerate()
            .map(|(place, (key, node, reach))| {
                let label = labels.contains(key);
                (use_to_an_agent(place, node, *reach, label), place)
            })
            .collect();
        ranked.sort_unstable();
        let mut kept = vec![false; visited.len()];
        for (_, place) in &ranked[..MAX_NODES] {
            kept[*place] = true;
        }
        let mut kept = kept.into_iter();
        visited.retain(|_| kept.next().unwrap_or(false));
    }
    let listed = visited
        .into_iter()
        .map(|(key, node, _)| (key, node))
        .collect();
    (listed, dropped)
}

/// What lies within the elements that take a click and have no words of their
/// own, down to the first words: a page often puts those in an element beneath
/// the one that listens, and without them an agent cannot tell what it would
/// click. What lies between the two is one of them, since without it the words
/// would not be listed as within the element. `visited` holds an element
/// before its children.
fn labels(visited: &[(ObjectKey, RawNode, Reach)]) -> BTreeSet<&ObjectKey> {
    let mut labels = BTreeSet::new();
    for (key, node, _) in visited {
        if !has_words(node) && (takes_click(node) || labels.contains(key)) {
            labels.extend(&node.children);
        }
    }
    labels
}

fn has_words(node: &RawNode) -> bool {
    node.name.is_some() || node.text.is_some()
}

fn takes_click(node: &RawNode) -> bool {
    node.actions.iter().any(|action| {
        CLICKS
            .iter()
            .any(|click| click.eq_ignore_ascii_case(action))
    })
}

/// How a node ranks for listing, the most useful lowest. `label` says that it
/// is one of the [`labels`].
fn use_to_an_agent(place: usize, node: &RawNode, reach: Reach, label: bool) -> u8 {
    let is = |state| node.is(state);
    let takes_actions = [
        "focusable",
        "selectable",
        "checkable",
        "editable",
        "expandable",
    ]
    .into_iter()
    .any(is)
        || takes_click(node);
    if place == 0 || node.focused {
        0
    } else if takes_actions && reach == Reach::FocusedChoices {
        1
    } else if takes_actions && is("showing") {
        2
    } else if label && is("showing") {
        3
    } else if is("showing") && has_words(node) {
        4
    } else {
        5
    }
}

#[cfg(test)]
mod tests {
    use std::ops::ControlFlow;

    use waldo_protocol::ProtocolError;

    use super::{LeftOut, MAX_NODES, MAX_READS, Reach, most_useful, walk};
    use crate::{ObjectKey, RawNode};

    /// A tree given as each node's reach and children, and what a walk of it
    /// visited, read and left out.
    fn walked(tree: &[(Reach, Vec<usize>)]) -> (Vec<usize>, usize, LeftOut) {
        let one_by_one = walked_reading(tree, 1);
        for at_once in [2, 7, MAX_READS] {
            let (visited, reads, left_out) = walked_reading(tree, at_once);
            assert_eq!((&visited, left_out), (&one_by_one.0, one_by_one.2));
            assert_eq!(reads, one_by_one.1, "{at_once} at once");
        }
        one_by_one
    }

    fn walked_reading(
        tree: &[(Reach, Vec<usize>)],
        at_once: usize,
    ) -> (Vec<usize>, usize, LeftOut) {
        let mut visited = Vec::new();
        let mut reads = 0;
        let left_out = walk(
            0_usize,
            tree[0].clone(),
            at_once,
            |keys| {
                assert!(keys.len() <= at_once);
                reads += keys.len();
                Ok(keys.iter().map(|key| Some(tree[*key].clone())).collect())
            },
            |node: &(Reach, Vec<usize>)| (node.0, node.1.as_slice()),
            |key, _, _| {
                visited.push(key);
                ControlFlow::Continue(())
            },
        )
        .unwrap();
        (visited, reads, left_out)
    }

    fn leaves(tree: &mut Vec<(Reach, Vec<usize>)>, count: usize) -> Vec<usize> {
        let first = tree.len();
        tree.resize(first + count, (Reach::Showing, Vec::new()));
        (first..first + count).collect()
    }

    #[test]
    fn what_is_showing_is_read_before_hidden_elements_nearer_the_root() {
        // The root holds a hidden panel of 1000, a drop-down of two, and a
        // page two levels down.
        let mut tree = vec![
            (Reach::Showing, vec![1, 2, 3]),
            (Reach::Hidden, Vec::new()),
            (Reach::Choices, Vec::new()),
            (Reach::Showing, vec![4]),
            (Reach::Showing, Vec::new()),
        ];
        tree[1].1 = leaves(&mut tree, 1000);
        tree[2].1 = leaves(&mut tree, 2);
        tree[4].1 = leaves(&mut tree, 5);
        let (visited, reads, left_out) = walked(&tree);

        assert_eq!(visited[..5], [0, 1, 2, 3, 4]);
        assert_eq!(visited[5..10], tree[4].1);
        assert_eq!(visited[10..12], tree[2].1);
        assert_eq!(visited[12..], tree[1].1[..MAX_NODES - 12]);
        assert_eq!(reads, MAX_NODES - 1);
        assert_eq!(
            left_out,
            LeftOut {
                showing: false,
                hidden: true
            }
        );
    }

    #[test]
    fn a_walk_stops_at_each_limit_and_says_what_it_left_out() {
        for (reach, limit) in [
            (Reach::Showing, MAX_READS),
            (Reach::FocusedChoices, MAX_READS),
            (Reach::Choices, MAX_NODES),
            (Reach::Hidden, MAX_NODES),
        ] {
            for (count, cut) in [(limit - 1, false), (limit, true)] {
                let mut tree = vec![(reach, Vec::new())];
                tree[0].1 = leaves(&mut tree, count);
                let (visited, reads, left_out) = walked(&tree);
                assert_eq!(visited.len(), limit, "{reach:?} {count}");
                assert_eq!(reads, limit - 1);
                assert_eq!(left_out.nothing(), !cut);
                assert_eq!(left_out.showing, cut && reach == Reach::Showing);
            }
        }
    }

    #[test]
    fn hidden_elements_are_left_unread_once_the_window_shows_as_many_as_are_listed() {
        let mut tree = vec![(Reach::Showing, vec![1]), (Reach::Hidden, Vec::new())];
        tree[1].1 = leaves(&mut tree, 3);
        let showing = leaves(&mut tree, MAX_NODES);
        tree[0].1.extend(showing);
        let (visited, _, left_out) = walked(&tree);
        assert_eq!(visited.len(), MAX_NODES + 2);
        assert!(left_out.hidden && !left_out.showing);
    }

    #[test]
    fn a_focused_drop_down_gives_its_choices_through_its_hidden_menu() {
        // The page shows as many elements as are listed, and a drop-down
        // whose menu is hidden.
        for (reach, listed) in [(Reach::FocusedChoices, true), (Reach::Choices, false)] {
            let mut tree = vec![
                (Reach::Showing, vec![1]),
                (reach, vec![2]),
                (Reach::Hidden, vec![3]),
                (Reach::Hidden, Vec::new()),
            ];
            let showing = leaves(&mut tree, MAX_NODES);
            tree[0].1.extend(showing);
            let (visited, _, _) = walked(&tree);
            assert_eq!(visited.contains(&3), listed, "{reach:?}");
        }
    }

    #[test]
    fn a_walk_broken_off_reads_no_further() {
        let mut reads = 0;
        let left_out = walk(
            0_usize,
            (1..=10).collect::<Vec<_>>(),
            1,
            |_| {
                reads += 1;
                Ok(vec![Some(Vec::new())])
            },
            |children: &Vec<usize>| (Reach::Showing, children.as_slice()),
            |key, _, _| {
                if key == 3 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        )
        .unwrap();
        assert!(left_out.nothing());
        assert_eq!(reads, 3);
    }

    #[test]
    fn what_is_showing_beneath_a_hidden_element_is_visited_at_once_however_many_are_read_together()
    {
        let tree = [
            (Reach::Showing, vec![1, 2, 3]),
            (Reach::Hidden, vec![4, 5]),
            (Reach::Showing, Vec::new()),
            (Reach::Showing, Vec::new()),
            (Reach::Showing, vec![6]),
            (Reach::Showing, Vec::new()),
            (Reach::Showing, Vec::new()),
        ];
        assert_eq!(walked(&tree).0, [0, 1, 2, 3, 4, 6, 5]);
    }

    #[test]
    fn a_hidden_element_that_cannot_be_read_fails_only_a_walk_that_comes_to_it() {
        let mut tree = vec![
            (Reach::Hidden, vec![1, 2]),
            (Reach::Showing, Vec::new()),
            (Reach::Showing, Vec::new()),
        ];
        for (showing, comes_to_it) in [(MAX_NODES, false), (3, true)] {
            tree.truncate(3);
            tree[1].1 = leaves(&mut tree, showing);
            let visits = |at_once| {
                let mut visited = 0;
                walk(
                    0_usize,
                    tree[0].clone(),
                    at_once,
                    |keys| {
                        if keys.contains(&2) {
                            return Err(ProtocolError::backend_failure("unanswered", true));
                        }
                        Ok(keys.iter().map(|key| Some(tree[*key].clone())).collect())
                    },
                    |node: &(Reach, Vec<usize>)| (node.0, node.1.as_slice()),
                    |_, _, _| {
                        visited += 1;
                        ControlFlow::Continue(())
                    },
                )
                .ok()
                .map(|_| visited)
            };
            let expected = (!comes_to_it).then_some(showing + 2);
            assert_eq!([visits(1), visits(128)], [expected; 2]);
        }
    }

    #[test]
    fn a_drop_down_is_read_sooner_once_it_is_focused_or_open() {
        let reach = |states: &[&str]| Reach::of_children(|state| states.contains(&state));
        assert_eq!(reach(&["showing", "expandable"]), Reach::Choices);
        assert_eq!(
            reach(&["showing", "expandable", "focused"]),
            Reach::FocusedChoices
        );
        assert_eq!(
            reach(&["showing", "expandable", "focused", "expanded"]),
            Reach::FocusedChoices
        );
        assert_eq!(
            reach(&["showing", "expandable", "expanded"]),
            Reach::Showing
        );
        assert_eq!(reach(&["showing"]), Reach::Showing);
        assert_eq!(reach(&["expandable", "focused"]), Reach::Hidden);
    }

    #[test]
    fn a_long_list_keeps_what_an_agent_can_act_on_then_what_it_can_read() {
        let node = |place: usize, name: Option<&str>, states: &[&str]| {
            let raw = RawNode {
                accessible_id: None,
                role: "static".into(),
                name: name.map(str::to_owned),
                value: None,
                text: None,
                states: states.iter().map(|state| (*state).to_owned()).collect(),
                bounds: None,
                actions: Vec::new(),
                children: Vec::new(),
                focused: states.contains(&"focused"),
            };
            let key = ObjectKey {
                name: ":1.7".into(),
                path: format!("/{place}"),
            };
            let reach = if states.contains(&"selectable") {
                Reach::FocusedChoices
            } else {
                Reach::Showing
            };
            (key, raw, reach)
        };
        let mut visited = vec![node(0, None, &[])];
        for place in 1..=MAX_NODES {
            visited.push(node(place, None, &["showing"]));
        }
        let words = visited.len();
        visited.push(node(words, Some("words"), &["showing"]));
        visited.push(node(words + 1, None, &["showing", "focusable"]));
        visited.push(node(words + 2, Some("choice"), &["selectable"]));
        visited.push(node(words + 3, None, &["focused"]));
        visited.push(node(words + 4, Some("hidden"), &["focusable"]));

        let (listed, dropped) = most_useful(visited);
        let listed: Vec<_> = listed.into_iter().map(|(key, _)| key.path).collect();
        assert!(dropped);
        assert_eq!(listed.len(), MAX_NODES);
        assert_eq!(listed[0], "/0");
        let expected: Vec<_> = (words..words + 4)
            .map(|place| format!("/{place}"))
            .collect();
        assert_eq!(listed[MAX_NODES - 4..], expected);

        // What only lists a click is kept, and not what lies within it or lists
        // what Chromium does of everything.
        let listing = |place, action: &str| {
            let (key, mut raw, reach) = node(place, Some("words"), &["showing"]);
            raw.actions = vec![action.to_owned(), "showContextMenu".to_owned()];
            (key, raw, reach)
        };
        let mut visited = vec![node(0, None, &[])];
        for place in 1..=MAX_NODES {
            let action = ["clickAncestor", "doDefault"][place % 2];
            visited.push(listing(place, action));
        }
        visited.push(listing(MAX_NODES + 1, "click"));
        visited.push(listing(MAX_NODES + 2, "Press"));
        let (listed, _) = most_useful(visited);
        let last: Vec<_> = listed[MAX_NODES - 2..]
            .iter()
            .map(|(key, _)| key.path.clone())
            .collect();
        assert_eq!(last, [257, 258].map(|place| format!("/{place}")));

        // The words within one that has none are kept before other words.
        let (key, mut card, reach) = listing(MAX_NODES + 1, "click");
        card.name = None;
        let (inner, mut wrapper, _) = node(MAX_NODES + 2, None, &["showing"]);
        let (words, label, _) = node(MAX_NODES + 3, Some("Buy"), &["showing"]);
        card.children = vec![inner.clone()];
        wrapper.children = vec![words.clone()];
        let mut visited = vec![node(0, None, &[])];
        visited.extend((1..=MAX_NODES).map(|place| node(place, Some("words"), &["showing"])));
        visited.push((key.clone(), card, reach));
        visited.push((inner.clone(), wrapper, reach));
        visited.push((words.clone(), label, reach));
        let (listed, _) = most_useful(visited);
        let last: Vec<_> = listed[MAX_NODES - 3..].iter().map(|(key, _)| key).collect();
        assert_eq!(last, [&key, &inner, &words]);

        // The choices of the drop-down being used outlast a page of links.
        let mut visited = vec![node(0, None, &[])];
        visited.extend((1..=MAX_NODES).map(|place| node(place, None, &["showing", "focusable"])));
        visited.push(node(MAX_NODES + 1, Some("choice"), &["selectable"]));
        let (listed, _) = most_useful(visited);
        assert_eq!(listed.last().unwrap().0.path, format!("/{}", MAX_NODES + 1));

        let (listed, dropped) = most_useful(vec![node(0, None, &[]), node(1, None, &[])]);
        assert_eq!((listed.len(), dropped), (2, false));
    }
}
