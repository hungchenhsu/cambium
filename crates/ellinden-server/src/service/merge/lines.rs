use std::ops::Range;

use ellinden_protocol::ApiError;
use imara_diff::{Algorithm, Diff, InternedInput};

use super::super::changeset;
use crate::requests::Edit;

/// A larger file is reported as a conflict: comparing two unrelated files takes time
/// that grows with the product of their line counts.
pub(super) const MAX_BYTES: usize = 1024 * 1024;
pub(super) const MAX_LINES: usize = 20_000;

const MARKERS: [&[u8]; 3] = [b"<<<<<<< target", b"=======", b">>>>>>> source"];

#[derive(PartialEq)]
struct Hunk {
    /// Every place in the base where the same change could have been reported.
    span: Range<usize>,
    before: Range<usize>,
    after: Vec<u8>,
}

/// Among repeated lines, such as closing braces, a diff has to choose one of several
/// equal places for a change. Two changes that could touch are treated as touching, so
/// that the result does not depend on that choice.
fn slide<T: PartialEq>(base: &[T], before: &Range<usize>, after: &[T]) -> Range<usize> {
    let Range { start, end } = *before;
    let mut span = before.clone();
    let mut extend = |at: usize, up: &dyn Fn(usize) -> bool, down: &dyn Fn(usize) -> bool| {
        let above = (0..at).take_while(|&k| up(k)).count();
        let below = (0..base.len() - at).take_while(|&k| down(k)).count();
        span = span.start.min(at - above)..span.end.max(at + below);
    };
    if start < end {
        extend(
            start,
            &|k| base[start - k - 1] == base[end - k - 1],
            &|_| false,
        );
        extend(end, &|_| false, &|k| base[start + k] == base[end + k]);
    }
    let n = after.len();
    if n > 0 {
        for at in [start, end] {
            extend(at, &|k| base[at - k - 1] == after[n - 1 - k % n], &|k| {
                base[at + k] == after[k % n]
            });
        }
    }
    span
}

fn hunks(base: &[u8], side: &[u8]) -> Vec<Hunk> {
    let input = InternedInput::new(base, side);
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    let mut hunks: Vec<_> = diff
        .hunks()
        .map(|h| {
            let before = h.before.start as usize..h.before.end as usize;
            let after = &input.after[h.after.start as usize..h.after.end as usize];
            Hunk {
                span: slide(&input.before, &before, after),
                before,
                after: after
                    .iter()
                    .flat_map(|&line| input.interner[line].iter().copied())
                    .collect(),
            }
        })
        .collect();
    // A later change can slide above an earlier one.
    for i in (1..hunks.len()).rev() {
        hunks[i - 1].span.start = hunks[i - 1].span.start.min(hunks[i].span.start);
    }
    hunks
}

#[derive(Default)]
pub(super) struct Merged {
    pub bytes: Vec<u8>,
    regions: Vec<Range<usize>>,
    markers: Vec<Range<usize>>,
}

impl Merged {
    pub fn clean(&self) -> bool {
        self.regions.is_empty()
    }

    fn marker(&mut self, marker: &[u8], eol: &[u8]) {
        if !self.bytes.is_empty() && !self.bytes.ends_with(b"\n") {
            self.bytes.extend_from_slice(eol);
        }
        self.markers
            .push(self.bytes.len()..self.bytes.len() + marker.len());
        self.bytes.extend_from_slice(marker);
        self.bytes.extend_from_slice(eol);
    }

    pub fn contexts(&self) -> impl Iterator<Item = &[u8]> {
        self.regions.iter().map(|region| {
            let start = self.bytes[..region.start]
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, b)| **b == b'\n')
                .nth(3)
                .map_or(0, |(n, _)| n + 1);
            let end = self.bytes[region.end..]
                .iter()
                .enumerate()
                .filter(|(_, b)| **b == b'\n')
                .nth(2)
                .map_or(self.bytes.len(), |(n, _)| region.end + n + 1);
            &self.bytes[start..end]
        })
    }

    /// `search` is what is left of the bytes that one request may search.
    pub async fn resolve(
        self,
        edits: &[Edit],
        field: &str,
        limit: usize,
        search: &mut usize,
    ) -> Result<Vec<u8>, ApiError> {
        if edits.is_empty() {
            return Err(ApiError::invalid(field, "Supply at least one edit"));
        }
        // Track byte origins through each exact replacement. Deleting a literal
        // separator elsewhere must never pay for one left in a conflict.
        let mut bytes = self.bytes;
        let mut origin = vec![0; bytes.len()];
        for marker in self.markers {
            origin[marker].fill(1);
        }
        for (i, edit) in edits.iter().enumerate() {
            *search = search.checked_sub(bytes.len()).ok_or_else(|| {
                ApiError::invalid(
                    field,
                    "Too many edits for files of this size; send fewer or use put",
                )
            })?;
            tokio::task::yield_now().await;
            let mut next = Vec::new();
            bytes = changeset::replace_tracking(
                &bytes,
                edit,
                &format!("{field}[{i}]"),
                limit,
                limit,
                |range, offset| {
                    next.resize(offset, 2);
                    next.extend_from_slice(&origin[range]);
                },
            )?;
            origin = next;
        }
        let mut offset = 0;
        if origin.contains(&1)
            || bytes.split_inclusive(|&b| b == b'\n').any(|line| {
                let start = offset;
                offset += line.len();
                let text = line.strip_suffix(b"\n").unwrap_or(line);
                let text = text.strip_suffix(b"\r").unwrap_or(text);
                MARKERS.contains(&text) && origin[start..start + text.len()].contains(&2)
            })
        {
            return Err(ApiError::invalid(
                field,
                "Remove all merge markers or use put",
            ));
        }
        Ok(bytes)
    }
}

fn append(out: &mut Vec<u8>, lines: &[&[u8]], range: Range<usize>, changes: &[Hunk]) {
    let mut at = range.start;
    for h in changes {
        for line in &lines[at..h.before.start] {
            out.extend_from_slice(line);
        }
        out.extend_from_slice(&h.after);
        at = h.before.end;
    }
    for line in &lines[at..range.end] {
        out.extend_from_slice(line);
    }
}

pub(super) fn merge(base: &[u8], target: &[u8], source: &[u8]) -> Merged {
    let lines: Vec<_> = base.split_inclusive(|&b| b == b'\n').collect();
    let eol: &[u8] = if target
        .split_inclusive(|&b| b == b'\n')
        .next()
        .is_some_and(|l| l.ends_with(b"\r\n"))
    {
        b"\r\n"
    } else {
        b"\n"
    };
    let sides = [hunks(base, target), hunks(base, source)];
    let mut out = Merged::default();
    let mut at = 0;
    let mut pos = [0, 0];
    while let Some(start) = (0..2)
        .filter_map(|s| sides[s].get(pos[s]))
        .map(|h| h.span.start)
        .min()
    {
        append(&mut out.bytes, &lines, at..start, &[]);
        let first = pos;
        at = start;
        // An edit on either side can bridge several edits on the other.
        loop {
            let previous = pos;
            for s in 0..2 {
                while let Some(h) = sides[s].get(pos[s])
                    && h.span.start <= at
                {
                    at = at.max(h.span.end);
                    pos[s] += 1;
                }
            }
            if pos == previous {
                break;
            }
        }
        let [left, right] = [0, 1].map(|s| &sides[s][first[s]..pos[s]]);
        if left.is_empty() || right.is_empty() || left == right {
            append(
                &mut out.bytes,
                &lines,
                start..at,
                if left.is_empty() { right } else { left },
            );
        } else {
            out.marker(MARKERS[0], eol);
            let begin = out.markers.last().unwrap().start;
            append(&mut out.bytes, &lines, start..at, left);
            out.marker(MARKERS[1], eol);
            append(&mut out.bytes, &lines, start..at, right);
            out.marker(MARKERS[2], eol);
            out.regions.push(begin..out.bytes.len());
        }
    }
    append(&mut out.bytes, &lines, at..lines.len(), &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, process::Command};

    #[test]
    fn byte_exact_clean_and_touching_changes() {
        assert_eq!(
            merge(b"a\r\nb\r\nc", b"\xff\r\nb\r\nc", b"a\r\nb\r\n").bytes,
            b"\xff\r\nb\r\n"
        );
        assert_eq!(merge(b"", b"same", b"same").bytes, b"same");
        let m = merge(b"a\nb\nc\nd\ne", b"A\nb\nc\nd\nE", b"a\nX\ne");
        assert_eq!(
            m.bytes,
            b"<<<<<<< target\nA\nb\nc\nd\nE\n=======\na\nX\ne\n>>>>>>> source\n"
        );
        assert_eq!(m.contexts().count(), 1);
        let m = merge(b"a\r\nb", b"a\r\nB", b"a\r\nC");
        assert_eq!(
            m.bytes,
            b"a\r\n<<<<<<< target\r\nB\r\n=======\r\nC\r\n>>>>>>> source\r\n"
        );
    }

    #[test]
    fn changes_among_repeated_lines_conflict_instead_of_guessing() {
        let text = |s: &str| s.split(' ').map(|l| format!("{l}\n")).collect::<String>();
        for (base, target, source) in [
            // Both add the same line, which a diff can report at either end of a run.
            (
                "a a a c c c c a a a",
                "a a c c c c a a a a",
                "a a a c c c c a a a a",
            ),
            ("x } } } y", "x } in } } } y", "x } } } } } y"),
            ("b a a b b", "b b a a b", "b a a b b b b"),
            // The target's second change slides up past its first, to where the source adds.
            ("a a a", "a c c a c", "c a a a"),
        ] {
            let [b, t, s] = [base, target, source].map(text);
            assert!(
                !merge(b.as_bytes(), t.as_bytes(), s.as_bytes()).clean(),
                "{base}"
            );
        }
    }

    #[tokio::test]
    async fn only_the_original_literal_marker_can_remain() {
        let file = || merge(b"=======\na\nx", b"=======\na\ny", b"=======\na\nz");
        let resolve = async |old: &str, new: &str| {
            let edit = Edit {
                old: Some(old.into()),
                old_b64: None,
                new: Some(new.into()),
                new_b64: None,
                replace_all: false,
            };
            file().resolve(&[edit], "e", 1024, &mut 1024).await
        };
        assert_eq!(
            resolve("<<<<<<< target\ny\n=======\nz\n>>>>>>> source\n", "ok")
                .await
                .unwrap(),
            b"=======\na\nok"
        );
        assert!(
            resolve("=======\na\n<<<<<<< target\ny\n", "")
                .await
                .is_err()
        );
        assert!(
            resolve(
                "<<<<<<< target\ny\n=======\nz\n>>>>>>> source\n",
                "=======\n"
            )
            .await
            .is_err()
        );
        let size = file().bytes.len();
        for (mut search, fits) in [(size, true), (size - 1, false)] {
            let edit = json!({"old":"<<<<<<< target\ny\n=======\nz\n>>>>>>> source\n","new":"ok"});
            let edits = [serde_json::from_value(edit).unwrap()];
            let result = file().resolve(&edits, "e", 1024, &mut search).await;
            assert_eq!(result.is_ok(), fits);
        }
    }
    struct R(u64);
    impl R {
        fn n(&mut self, m: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % m as u64) as usize
        }
    }
    fn edit(r: &mut R, b: &[String], repeat: bool) -> Vec<String> {
        let mut v = b.to_vec();
        for _ in 0..1 + r.n(3) {
            let k = r.n(3);
            let i = r.n(v.len() + 1);
            match k {
                0 if i < v.len() => {
                    v.remove(i);
                }
                1 if repeat && !v.is_empty() => {
                    // Copy a block, as when a function is added next to a similar one.
                    let from = r.n(v.len());
                    let to = v.len().min(from + 1 + r.n(3));
                    let block = v[from..to].to_vec();
                    v.splice(i..i, block);
                }
                1 => v.insert(i, format!("{}\n", r.n(9000))),
                _ if i < v.len() => v[i] = format!("{}\n", 9000 + r.n(9000)),
                _ => {}
            }
        }
        if r.n(12) == 0
            && let Some(l) = v.last_mut()
        {
            *l = l.trim_end().into();
        }
        v
    }

    /// Git's own algorithms disagree about repeated lines, so accept either answer.
    #[test]
    fn compare_with_git_merge_file() {
        let mut r = R(0x9E3779B97F4A7C15);
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for repeat in [false, true] {
            let mut clean = 0;
            for _ in 0..400 {
                let len = 10 + r.n(60);
                let b: Vec<String> = (0..len)
                    .map(|i| match r.n(6) {
                        0 => "\n".into(),
                        1 => "    }\n".into(),
                        _ => format!("    let v{i} = f({});\n", r.n(50)),
                    })
                    .collect();
                let (o, t) = (edit(&mut r, &b, repeat), edit(&mut r, &b, repeat));
                let (b, o, t) = (b.concat(), o.concat(), t.concat());
                let merged = merge(b.as_bytes(), o.as_bytes(), t.as_bytes());
                if !merged.clean() {
                    continue;
                }
                clean += 1;
                for (f, c) in [("b", &b), ("o", &o), ("t", &t)] {
                    fs::write(d.join(f), c).unwrap();
                }
                let git = ["myers", "histogram"].map(|algorithm| {
                    let g = Command::new("git")
                        .args(["merge-file", "-p", "-q", "--diff-algorithm", algorithm])
                        .args(["o", "b", "t"])
                        .current_dir(d)
                        .output()
                        .unwrap();
                    assert!(matches!(g.status.code(), Some(0..=127)), "{g:?}");
                    g.status.success().then_some(g.stdout)
                });
                assert!(
                    git.contains(&Some(merged.bytes)),
                    "base={b:?} target={o:?} source={t:?}"
                );
            }
            assert!((100..400).contains(&clean), "{clean}");
        }
    }
}
