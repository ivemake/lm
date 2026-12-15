//! Measure visible Markdown text across style boundaries. A grapheme is the
//! smallest unit that can be wrapped or clipped; ANSI styles don't count as text.
use std::{borrow::Cow, ops::Range};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{Row, Span, Style, push_span};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BreakSpace {
    No,
    Discard,
    Preserve,
}

pub(super) struct Cluster {
    end: usize,
    pub(super) width: usize,
    pub(super) space: BreakSpace,
}

struct Run {
    end: usize,
    style: Style,
    preserve_space: bool,
}

pub(super) fn visible(spans: &[Span]) -> Cow<'_, str> {
    match spans {
        [] => Cow::Borrowed(""),
        [span] => Cow::Borrowed(&span.text),
        _ => Cow::Owned(spans.iter().map(|span| span.text.as_str()).collect()),
    }
}

fn graphemes(text: &str) -> impl Iterator<Item = (usize, &str, usize)> {
    text.grapheme_indices(true)
        .map(|(start, grapheme)| (start, grapheme, grapheme.width()))
}

/// Total width and widest indivisible grapheme, without building rendering runs.
pub(super) fn measure(spans: &[Span]) -> (usize, usize) {
    graphemes(&visible(spans)).fold((0, 0), |(total, max), (_, _, width)| {
        (total + width, max.max(width))
    })
}

pub(super) struct Text<'a> {
    visible: Cow<'a, str>,
    runs: Vec<Run>,
    pub(super) clusters: Vec<Cluster>,
}

impl<'a> Text<'a> {
    pub(super) fn new(spans: &'a [Span]) -> Self {
        let visible = visible(spans);
        let mut end = 0;
        let runs: Vec<_> = spans
            .iter()
            .filter(|span| !span.text.is_empty())
            .map(|span| {
                end += span.text.len();
                Run {
                    end,
                    style: span.style,
                    preserve_space: span.preserve_space,
                }
            })
            .collect();
        let mut run = 0;
        let clusters = graphemes(&visible)
            .map(|(start, grapheme, width)| {
                while runs[run].end <= start {
                    run += 1;
                }
                // A space with a combining mark is not a break, nor are
                // non-breaking spaces. Inline code may break without trimming.
                let space = if grapheme.chars().all(char::is_whitespace)
                    && !matches!(grapheme, "\u{a0}" | "\u{2007}" | "\u{202f}")
                {
                    if runs[run].preserve_space {
                        BreakSpace::Preserve
                    } else {
                        BreakSpace::Discard
                    }
                } else {
                    BreakSpace::No
                };
                Cluster {
                    end: start + grapheme.len(),
                    width,
                    space,
                }
            })
            .collect();
        Self {
            visible,
            runs,
            clusters,
        }
    }

    pub(super) fn offset(&self, cluster: usize) -> usize {
        if cluster == 0 {
            0
        } else {
            self.clusters[cluster - 1].end
        }
    }

    pub(super) fn append(&self, range: Range<usize>, row: &mut Row, bold: bool) {
        let mut start = self.offset(range.start);
        let end = self.offset(range.end);
        let first = self.runs.partition_point(|run| run.end <= start);
        for run in &self.runs[first..] {
            if start == end {
                break;
            }
            let stop = run.end.min(end);
            let style = Style {
                bold: bold || run.style.bold,
                ..run.style
            };
            push_span(&mut row.spans, &self.visible[start..stop], style);
            start = stop;
        }
    }
}

/// The byte length that fits, using the same cluster widths as layout.
pub(super) fn fitting_bytes(visible: &str, mut width: usize) -> usize {
    for (start, _, cells) in graphemes(visible) {
        let Some(remaining) = width.checked_sub(cells) else {
            return start;
        };
        width = remaining;
    }
    visible.len()
}
