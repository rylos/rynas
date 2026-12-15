//! B6 (part 3): a unified diff of two texts (the file manager's "Compare" of two versions).
//!
//! Lines are compared whole (with their line ending). The common start and end are taken off
//! first, then Myers' O(ND) algorithm finds the shortest edit of the rest, bounded: past
//! `max_d` differences the changed region is given as removed and added whole
//! (`approximate`), so two unrelated 1 MiB files never cost more than a bounded amount of
//! time and memory (the trace is O(D²)).

/// One line of the edit, with its index in `a` and / or `b`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Equal(usize, usize),
    Del(usize),
    Ins(usize),
}

/// A unified diff and whether its edit is not the shortest one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unified {
    /// Empty when the texts are equal.
    pub text: String,
    pub approximate: bool,
}

/// The default bound of [`unified`]: differences counted beyond this are shown whole.
pub const MAX_D: usize = 4000;

/// The unified diff of `a` → `b` with `context` lines around each change (`--- a_label`,
/// `+++ b_label`, `@@ -l,n +l,n @@` hunks; `\ No newline at end of file` after a last line
/// without one).
pub fn unified(a: &str, b: &str, a_label: &str, b_label: &str, context: usize, max_d: usize) -> Unified {
    let la: Vec<&str> = a.split_inclusive('\n').collect();
    let lb: Vec<&str> = b.split_inclusive('\n').collect();
    let (ops, approximate) = edit(&la, &lb, max_d);
    if ops.iter().all(|o| matches!(o, Op::Equal(..))) {
        return Unified { text: String::new(), approximate: false };
    }
    let mut out = format!("--- {a_label}\n+++ {b_label}\n");
    // positions in a and b before each op
    let mut pos = Vec::with_capacity(ops.len() + 1);
    let (mut ai, mut bi) = (0usize, 0usize);
    for o in &ops {
        pos.push((ai, bi));
        match o {
            Op::Equal(..) => {
                ai += 1;
                bi += 1;
            }
            Op::Del(_) => ai += 1,
            Op::Ins(_) => bi += 1,
        }
    }
    pos.push((ai, bi));
    let changes: Vec<usize> = ops.iter().enumerate().filter(|(_, o)| !matches!(o, Op::Equal(..))).map(|(i, _)| i).collect();
    let mut i = 0;
    while i < changes.len() {
        let start = changes[i].saturating_sub(context);
        let mut end = changes[i];
        // changes closer than two contexts share a hunk
        while i + 1 < changes.len() && changes[i + 1] <= end + 2 * context + 1 {
            i += 1;
            end = changes[i];
        }
        let end = (end + context + 1).min(ops.len());
        let (a0, b0) = pos[start];
        let (a1, b1) = pos[end];
        let range = |s: usize, n: usize| if n == 0 { format!("{s},0") } else if n == 1 { format!("{}", s + 1) } else { format!("{},{n}", s + 1) };
        out.push_str(&format!("@@ -{} +{} @@\n", range(a0, a1 - a0), range(b0, b1 - b0)));
        for o in &ops[start..end] {
            let (mark, line) = match *o {
                Op::Equal(x, _) => (' ', la[x]),
                Op::Del(x) => ('-', la[x]),
                Op::Ins(y) => ('+', lb[y]),
            };
            out.push(mark);
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
        i += 1;
    }
    Unified { text: out, approximate }
}

/// The edit of `a` → `b`: the common start and end, the shortest edit of the middle (or the
/// middle removed and added whole past `max_d`, then `true`).
fn edit(a: &[&str], b: &[&str], max_d: usize) -> (Vec<Op>, bool) {
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..].iter().rev().zip(b[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (ma, mb) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let mut ops: Vec<Op> = (0..pre).map(|i| Op::Equal(i, i)).collect();
    let (mid, approximate) = match myers(ma, mb, max_d) {
        Some(m) => (m, false),
        None => {
            let mut m: Vec<Op> = (0..ma.len()).map(Op::Del).collect();
            m.extend((0..mb.len()).map(Op::Ins));
            (m, true)
        }
    };
    ops.extend(mid.into_iter().map(|o| match o {
        Op::Equal(x, y) => Op::Equal(x + pre, y + pre),
        Op::Del(x) => Op::Del(x + pre),
        Op::Ins(y) => Op::Ins(y + pre),
    }));
    let (ea, eb) = (a.len() - suf, b.len() - suf);
    ops.extend((0..suf).map(|i| Op::Equal(ea + i, eb + i)));
    (ops, approximate)
}

/// Myers' shortest edit of `a` → `b`, `None` past `max_d` differences.
fn myers(a: &[&str], b: &[&str], max_d: usize) -> Option<Vec<Op>> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    if n == 0 || m == 0 {
        let mut ops: Vec<Op> = (0..a.len()).map(Op::Del).collect();
        ops.extend((0..b.len()).map(Op::Ins));
        return Some(ops);
    }
    let max = (n + m) as usize;
    let off = max as isize + 1;
    let mut v = vec![0isize; 2 * max + 3];
    // trace[d]: v[-d-1 ..= d+1] as it was before step d
    let mut trace: Vec<Vec<isize>> = Vec::new();
    for d in 0..=(max.min(max_d) as isize) {
        trace.push(v[(off - d - 1) as usize..=(off + d + 1) as usize].to_vec());
        let mut k = -d;
        while k <= d {
            let i = (off + k) as usize;
            let mut x = if k == -d || (k != d && v[i - 1] < v[i + 1]) { v[i + 1] } else { v[i - 1] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[i] = x;
            if x >= n && y >= m {
                return Some(backtrack(&trace, n, m));
            }
            k += 2;
        }
    }
    None
}

fn backtrack(trace: &[Vec<isize>], n: isize, m: isize) -> Vec<Op> {
    let mut ops = Vec::new();
    let (mut x, mut y) = (n, m);
    for (d, v) in trace.iter().enumerate().rev() {
        let d = d as isize;
        // v holds k = -d-1 ..= d+1 at index k + d + 1
        let at = |k: isize| v[(k + d + 1) as usize];
        let k = x - y;
        let prev_k = if k == -d || (k != d && at(k - 1) < at(k + 1)) { k + 1 } else { k - 1 };
        let prev_x = at(prev_k);
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            ops.push(Op::Equal((x - 1) as usize, (y - 1) as usize));
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            if x == prev_x {
                ops.push(Op::Ins((y - 1) as usize));
            } else {
                ops.push(Op::Del((x - 1) as usize));
            }
        }
        x = prev_x;
        y = prev_y;
    }
    ops.reverse();
    ops
}

/// Whether bytes are text for a diff: no NUL byte and valid UTF-8.
pub fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_texts_have_no_diff() {
        let u = unified("a\nb\n", "a\nb\n", "a", "b", 3, MAX_D);
        assert!(u.text.is_empty() && !u.approximate);
    }

    #[test]
    fn a_changed_line_in_its_context() {
        let a = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        let b = "1\n2\n3\n4\nfive\n6\n7\n8\n9\n";
        let u = unified(a, b, "old", "new", 3, MAX_D);
        assert_eq!(u.text, "--- old\n+++ new\n@@ -2,7 +2,7 @@\n 2\n 3\n 4\n-5\n+five\n 6\n 7\n 8\n");
    }

    #[test]
    fn far_apart_changes_make_two_hunks_and_added_lines_count() {
        let a: String = (1..=20).map(|i| format!("{i}\n")).collect();
        let b: String = (1..=20)
            .map(|i| match i {
                2 => "two\n".to_string(),
                19 => "19\nextra\n".to_string(),
                _ => format!("{i}\n"),
            })
            .collect();
        let u = unified(&a, &b, "a", "b", 1, MAX_D);
        assert_eq!(u.text.matches("@@ ").count(), 2, "{}", u.text);
        assert!(u.text.contains("-2\n+two\n"), "{}", u.text);
        assert!(u.text.contains("+extra\n"), "{}", u.text);
        // the added line's hunk: one line of a, two of b
        assert!(u.text.contains("@@ -19,2 +19,3 @@"), "{}", u.text);
    }

    #[test]
    fn empty_sides_and_missing_final_newline() {
        let u = unified("", "new\n", "a", "b", 3, MAX_D);
        assert_eq!(u.text, "--- a\n+++ b\n@@ -0,0 +1 @@\n+new\n");
        let u = unified("x\n", "", "a", "b", 3, MAX_D);
        assert_eq!(u.text, "--- a\n+++ b\n@@ -1 +0,0 @@\n-x\n");
        let u = unified("x", "y", "a", "b", 3, MAX_D);
        assert_eq!(u.text, "--- a\n+++ b\n@@ -1 +1 @@\n-x\n\\ No newline at end of file\n+y\n\\ No newline at end of file\n");
    }

    #[test]
    fn past_the_bound_the_region_is_shown_whole() {
        let a: String = (0..50).map(|i| format!("a{i}\n")).collect();
        let b: String = (0..50).map(|i| format!("b{i}\n")).collect();
        let u = unified(&a, &b, "a", "b", 3, 10);
        assert!(u.approximate);
        assert_eq!(u.text.lines().filter(|l| l.starts_with('-') && !l.starts_with("---")).count(), 50);
        assert_eq!(u.text.lines().filter(|l| l.starts_with('+') && !l.starts_with("+++")).count(), 50);
        let exact = unified(&a, &b, "a", "b", 3, MAX_D);
        assert!(!exact.approximate);
    }

    #[test]
    fn the_shortest_edit_keeps_common_lines() {
        let a = "a\nb\nc\na\nb\nb\na\n";
        let b = "c\nb\na\nb\na\nc\n";
        let (ops, approx) = edit(&a.split_inclusive('\n').collect::<Vec<_>>(), &b.split_inclusive('\n').collect::<Vec<_>>(), MAX_D);
        assert!(!approx);
        // the classic example: D = 5
        assert_eq!(ops.iter().filter(|o| !matches!(o, Op::Equal(..))).count(), 5);
        assert!(is_text(b"hello\n") && !is_text(b"a\0b") && !is_text(&[0xff, 0xfe]));
    }
}
