//! Milli-style bucket ranking for search results.
//!
//! Read this module as a pipeline:
//! 1. Match each query token against document tokens.
//! 2. Choose the best non-overlapping alignment across those token matches.
//! 3. Turn that alignment into quality signals.
//! 4. Combine quality, recency, and BM25 into a lexicographic bucket score.
//!
//! The implementation is split by stage:
//! - [`matching`] holds low-level word matching and edit distance logic.
//! - [`alignment`] solves the "best non-overlapping token assignment" problem.
//! - [`policy`] defines the ordered score types and tuning rules.

mod alignment;
mod folding;
mod matching;
mod policy;

use crate::search::is_word_token;
#[cfg(feature = "perf-log")]
use std::time::Instant;

use self::alignment::{alignment_exactness_signals, choose_best_alignment, trim_match_candidates};
pub(crate) use self::folding::fold_str;
pub use self::matching::edit_distance_bounded;
#[cfg(test)]
use self::matching::subsequence_match;
pub(crate) use self::matching::{
    classify_fuzzy_edit, does_word_match, does_word_match_fast, does_word_match_fast_raw,
    max_edit_distance, prefix_match_for_query_word, query_allows_fuzzy_recall, FuzzyEditKind,
    PrefixMatch, WordMatchKind, NON_FINAL_PREFIX_MIN_QUERY_CHARS,
};
use self::policy::{compute_quality_detail, compute_quality_tier, compute_recency_bucket};
#[cfg(test)]
use self::policy::{
    recency_bucket_last_day_max_age_secs, recency_bucket_last_hour_max_age_secs,
    recency_bucket_last_month_max_age_secs, recency_bucket_last_quarter_max_age_secs,
    recency_bucket_last_week_max_age_secs,
};
pub use self::policy::{
    BucketScore, CoverageBand, MatchClassBand, PhraseShapeBand, PrefixPreferenceBand,
    PrefixPreferenceQuery, QualityDetail, QualityTier, RecencyBucket, LARGE_DOC_THRESHOLD_BYTES,
};

/// Canonical parsed representation of the text that ranking consumes.
///
/// Raw tokens, folded tokens, and full-query exactness text are derived
/// together by [`PreparedQuery::new`]. Keeping those correlated
/// values private prevents callers from constructing internally inconsistent
/// scoring contexts.
#[derive(Debug, Clone)]
pub struct PreparedQuery {
    raw_text: String,
    folded_text: String,
    tokens: Vec<PreparedQueryToken>,
}

#[derive(Debug, Clone)]
struct PreparedQueryToken {
    raw: String,
    folded: String,
}

impl PreparedQuery {
    pub fn new(raw_text: &str) -> Self {
        let tokens = crate::search::tokenize_words(raw_text)
            .into_iter()
            .map(|(_, _, raw)| PreparedQueryToken {
                folded: fold_str(&raw),
                raw,
            })
            .collect();
        let folded_text = if crate::search::is_symbol_bearing_query(raw_text) {
            fold_str(raw_text)
        } else {
            // Whitespace is a separator for ordinary word queries, not exact
            // literal structure. Symbol-bearing queries retain it verbatim.
            fold_str(&raw_text.split_whitespace().collect::<Vec<_>>().join(" "))
        };

        Self {
            raw_text: raw_text.to_string(),
            folded_text,
            tokens,
        }
    }

    pub(crate) fn raw_text(&self) -> &str {
        &self.raw_text
    }

    pub(crate) fn word_texts(&self) -> impl Iterator<Item = &str> {
        self.tokens
            .iter()
            .map(|token| token.raw.as_str())
            .filter(|token| is_word_token(token))
    }

    pub(crate) fn last_word_is_prefix(&self) -> bool {
        self.raw_text
            .ends_with(|character: char| character.is_alphanumeric())
    }

    pub(crate) fn literal_sequence(&self) -> Option<&str> {
        crate::search::is_symbol_bearing_query(&self.raw_text).then_some(&self.raw_text)
    }
}

/// Context for computing bucket scores on a candidate document.
/// Groups the document-derived and query-derived parameters.
pub struct ScoringContext<'a> {
    /// Pre-tokenized, mode-specific document representation
    pub document: &'a PreparedDocument<'a>,
    /// Canonical parsed query; all correlated query-side data lives here.
    pub query: &'a PreparedQuery,
    /// Optional prefix preference for ranking
    pub prefix_preference: Option<PrefixPreferenceQuery<'a>>,
    /// Document timestamp (unix seconds)
    pub timestamp: i64,
    /// Current time (unix seconds)
    pub now: i64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TokenSpan {
    start: usize,
    end: usize,
}

#[derive(Debug)]
pub struct SmallPreparedDocument<'a> {
    content: &'a str,
    content_folded: String,
    token_spans: Vec<TokenSpan>,
    folded_tokens: Vec<String>,
}

#[derive(Debug)]
enum LargeFastCaseMode {
    Ascii,
    Unicode,
}

#[derive(Debug)]
pub struct LargeFastPreparedDocument<'a> {
    content: &'a str,
    token_spans: Vec<TokenSpan>,
    case_mode: LargeFastCaseMode,
}

#[derive(Debug)]
pub enum PreparedDocument<'a> {
    Small(SmallPreparedDocument<'a>),
    LargeFast(LargeFastPreparedDocument<'a>),
}

impl<'a> PreparedDocument<'a> {
    #[cfg(feature = "perf-log")]
    fn token_count(&self) -> usize {
        match self {
            Self::Small(doc) => doc.token_spans.len(),
            Self::LargeFast(doc) => doc.token_spans.len(),
        }
    }

    fn starts_with_case_insensitive(&self, needle_folded: &str) -> bool {
        match self {
            Self::Small(doc) => doc.content_folded.starts_with(needle_folded),
            Self::LargeFast(doc) => match doc.case_mode {
                LargeFastCaseMode::Ascii => {
                    starts_with_ignore_ascii_case(doc.content, needle_folded)
                }
                LargeFastCaseMode::Unicode => fold_str(doc.content).starts_with(needle_folded),
            },
        }
    }

    fn contains_case_insensitive(&self, needle_folded: &str) -> bool {
        match self {
            Self::Small(doc) => doc.content_folded.contains(needle_folded),
            Self::LargeFast(doc) => match doc.case_mode {
                LargeFastCaseMode::Ascii => contains_ignore_ascii_case(doc.content, needle_folded),
                LargeFastCaseMode::Unicode => fold_str(doc.content).contains(needle_folded),
            },
        }
    }
}

impl<'a> SmallPreparedDocument<'a> {
    fn raw_token(&self, index: usize) -> &'a str {
        raw_token_from(self.content, self.token_spans[index])
    }

    fn folded_token(&self, index: usize) -> &str {
        self.folded_tokens[index].as_str()
    }
}

impl<'a> LargeFastPreparedDocument<'a> {
    fn for_each_token(&self, mut visit: impl FnMut(usize, &'a str) -> bool) {
        for_each_prepared_token(self.content, &self.token_spans, &mut visit)
    }
}

fn raw_token_from(content: &str, span: TokenSpan) -> &str {
    &content[span.start..span.end]
}

fn for_each_prepared_token<'a>(
    content: &'a str,
    token_spans: &[TokenSpan],
    visit: &mut impl FnMut(usize, &'a str) -> bool,
) {
    for (dpos, span) in token_spans.iter().copied().enumerate() {
        if !visit(dpos, raw_token_from(content, span)) {
            break;
        }
    }
}

pub(crate) fn prepare_document_for_ranking(content: &str) -> PreparedDocument<'_> {
    let token_spans = tokenize_for_ranking(content);

    if content.len() > LARGE_DOC_THRESHOLD_BYTES {
        PreparedDocument::LargeFast(LargeFastPreparedDocument {
            content,
            token_spans,
            case_mode: if content.is_ascii() {
                LargeFastCaseMode::Ascii
            } else {
                LargeFastCaseMode::Unicode
            },
        })
    } else {
        let content_folded = fold_str(content);
        let folded_tokens = token_spans
            .iter()
            .map(|span| fold_str(&content[span.start..span.end]))
            .collect();
        PreparedDocument::Small(SmallPreparedDocument {
            content,
            content_folded,
            token_spans,
            folded_tokens,
        })
    }
}

#[cfg(feature = "perf-log")]
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct RankingPerfBreakdown {
    pub doc_word_count: usize,
    pub query_word_count: usize,
    pub raw_candidate_count: usize,
    pub trimmed_candidate_count: usize,
    pub match_query_words_ns: u64,
    pub collect_candidates_ns: u64,
    pub alignment_ns: u64,
    pub quality_signals_ns: u64,
    pub exactness_ns: u64,
}

fn tokenize_for_ranking(content: &str) -> Vec<TokenSpan> {
    if content.is_ascii() {
        tokenize_for_ranking_ascii(content.as_bytes())
    } else {
        tokenize_for_ranking_unicode(content)
    }
}

fn tokenize_for_ranking_ascii(bytes: &[u8]) -> Vec<TokenSpan> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }

        let start = i;
        let is_word = bytes[i].is_ascii_alphanumeric();
        i += 1;

        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i].is_ascii_alphanumeric() == is_word
        {
            i += 1;
        }

        tokens.push(TokenSpan { start, end: i });
    }
    tokens
}

fn tokenize_for_ranking_unicode(content: &str) -> Vec<TokenSpan> {
    let mut tokens = Vec::new();
    let mut chars = content.char_indices().peekable();

    while let Some((start, ch)) = chars.next() {
        if ch.is_whitespace() {
            continue;
        }

        let is_word = ch.is_alphanumeric();
        let mut end = start + ch.len_utf8();

        while let Some(&(next_start, next_ch)) = chars.peek() {
            if next_ch.is_whitespace() || next_ch.is_alphanumeric() != is_word {
                break;
            }
            end = next_start + next_ch.len_utf8();
            chars.next();
        }

        tokens.push(TokenSpan { start, end });
    }

    tokens
}

/// Per-query-word match result
#[derive(Debug, Clone, Copy)]
struct WordMatch {
    /// Weight toward coarse coverage and tie-break detail.
    /// Punctuation tokens (like "://", ".") get 0 — they participate in
    /// proximity and highlighting only. Word tokens get len² (IDF proxy).
    query_weight: u16,
    query_char_len: usize,
    state: WordMatchState,
}

#[derive(Debug, Clone, Copy)]
enum WordMatchState {
    Unmatched,
    Exact {
        doc_word_pos: usize,
    },
    Prefix {
        doc_word_pos: usize,
    },
    SubwordPrefix {
        doc_word_pos: usize,
    },
    InfixSubstring {
        doc_word_pos: usize,
    },
    Fuzzy {
        doc_word_pos: usize,
        edit_dist: u8,
        typo_class: TypoClass,
    },
    Subsequence {
        doc_word_pos: usize,
        gaps: u8,
    },
}

impl WordMatch {
    fn unmatched(query_word: &str) -> Self {
        Self {
            query_weight: base_match_weight(query_word),
            query_char_len: query_word.chars().count(),
            state: WordMatchState::Unmatched,
        }
    }

    fn exact(query_word: &str, doc_word_pos: usize) -> Self {
        Self {
            query_weight: base_match_weight(query_word),
            query_char_len: query_word.chars().count(),
            state: WordMatchState::Exact { doc_word_pos },
        }
    }

    fn prefix(query_word: &str, doc_word_pos: usize) -> Self {
        Self {
            query_weight: base_match_weight(query_word),
            query_char_len: query_word.chars().count(),
            state: WordMatchState::Prefix { doc_word_pos },
        }
    }

    fn subword_prefix(query_word: &str, doc_word_pos: usize) -> Self {
        Self {
            query_weight: base_match_weight(query_word),
            query_char_len: query_word.chars().count(),
            state: WordMatchState::SubwordPrefix { doc_word_pos },
        }
    }

    fn infix_substring(query_word: &str, doc_word_pos: usize) -> Self {
        Self {
            query_weight: base_match_weight(query_word),
            query_char_len: query_word.chars().count(),
            state: WordMatchState::InfixSubstring { doc_word_pos },
        }
    }

    fn fuzzy(query_word: &str, doc_word_pos: usize, edit_dist: u8, typo_class: TypoClass) -> Self {
        Self {
            query_weight: base_match_weight(query_word),
            query_char_len: query_word.chars().count(),
            state: WordMatchState::Fuzzy {
                doc_word_pos,
                edit_dist,
                typo_class,
            },
        }
    }

    fn subsequence(query_word: &str, doc_word_pos: usize, gaps: u8) -> Self {
        Self {
            query_weight: base_match_weight(query_word),
            query_char_len: query_word.chars().count(),
            state: WordMatchState::Subsequence { doc_word_pos, gaps },
        }
    }

    fn doc_word_pos(self) -> Option<usize> {
        match self.state {
            WordMatchState::Unmatched => None,
            WordMatchState::Exact { doc_word_pos }
            | WordMatchState::Prefix { doc_word_pos }
            | WordMatchState::SubwordPrefix { doc_word_pos }
            | WordMatchState::InfixSubstring { doc_word_pos }
            | WordMatchState::Fuzzy { doc_word_pos, .. }
            | WordMatchState::Subsequence { doc_word_pos, .. } => Some(doc_word_pos),
        }
    }

    fn edit_distance(self) -> u8 {
        match self.state {
            WordMatchState::Unmatched
            | WordMatchState::Exact { .. }
            | WordMatchState::Prefix { .. }
            | WordMatchState::SubwordPrefix { .. }
            | WordMatchState::InfixSubstring { .. } => 0,
            WordMatchState::Fuzzy { edit_dist, .. } => edit_dist,
            WordMatchState::Subsequence { gaps, .. } => gaps.saturating_add(1),
        }
    }

    fn match_class_score(self) -> u8 {
        self.state.match_class_score()
    }

    fn matched_weight(self) -> u16 {
        match self.state {
            WordMatchState::Unmatched => 0,
            WordMatchState::Exact { .. } | WordMatchState::Prefix { .. } => self.query_weight,
            WordMatchState::SubwordPrefix { .. } | WordMatchState::InfixSubstring { .. } => {
                scaled_match_weight(
                    self.query_weight,
                    self.state.weight_multiplier(self.query_char_len),
                )
            }
            WordMatchState::Fuzzy { typo_class, .. } => scaled_match_weight(
                self.query_weight,
                typo_class.weight_multiplier(self.query_char_len),
            ),
            WordMatchState::Subsequence { .. } => scaled_match_weight(
                self.query_weight,
                self.state.weight_multiplier(self.query_char_len),
            ),
        }
    }
}

impl WordMatchState {
    fn match_class_score(self) -> u8 {
        match self {
            Self::Unmatched => 0,
            Self::Exact { .. } => 255,
            Self::Prefix { .. } => 240,
            Self::SubwordPrefix { .. } => 224,
            Self::InfixSubstring { .. } => 176,
            Self::Fuzzy { typo_class, .. } => typo_class.match_class_score(),
            Self::Subsequence { .. } => TypoClass::Subsequence.match_class_score(),
        }
    }

    fn weight_multiplier(self, query_char_len: usize) -> u16 {
        match self {
            Self::SubwordPrefix { .. } => SUBWORD_PREFIX_WEIGHT_MULTIPLIER,
            Self::InfixSubstring { .. } => INFIX_SUBSTRING_WEIGHT_MULTIPLIER,
            Self::Subsequence { .. } => {
                if query_char_len <= 4 {
                    SHORT_SUBSEQUENCE_WEIGHT_MULTIPLIER
                } else {
                    TypoClass::Subsequence.weight_multiplier(query_char_len)
                }
            }
            _ => MATCH_WEIGHT_SCALE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TypoClass {
    CommonTransposition,
    RepeatedCharEdit,
    InsertionOrDeletion,
    Substitution,
    MultiEdit,
    Subsequence,
}

impl TypoClass {
    fn match_class_score(self) -> u8 {
        match self {
            Self::CommonTransposition => 208,
            Self::RepeatedCharEdit => 192,
            Self::InsertionOrDeletion => 160,
            Self::Substitution => 144,
            Self::MultiEdit => 120,
            Self::Subsequence => 96,
        }
    }

    fn weight_multiplier(self, query_char_len: usize) -> u16 {
        if query_char_len == 3 {
            return match self {
                Self::CommonTransposition => SHORT_COMMON_TRANSPOSITION_WEIGHT_MULTIPLIER,
                Self::RepeatedCharEdit => SHORT_REPEATED_CHAR_WEIGHT_MULTIPLIER,
                Self::InsertionOrDeletion => SHORT_INSERTION_OR_DELETION_WEIGHT_MULTIPLIER,
                Self::Substitution => SHORT_SUBSTITUTION_WEIGHT_MULTIPLIER,
                Self::MultiEdit | Self::Subsequence => SHORT_MULTI_EDIT_WEIGHT_MULTIPLIER,
            };
        }

        match self {
            Self::CommonTransposition => COMMON_TRANSPOSITION_WEIGHT_MULTIPLIER,
            Self::RepeatedCharEdit => REPEATED_CHAR_WEIGHT_MULTIPLIER,
            Self::InsertionOrDeletion => INSERTION_OR_DELETION_WEIGHT_MULTIPLIER,
            Self::Substitution => SUBSTITUTION_WEIGHT_MULTIPLIER,
            Self::MultiEdit => MULTI_EDIT_WEIGHT_MULTIPLIER,
            Self::Subsequence => SUBSEQUENCE_WEIGHT_MULTIPLIER,
        }
    }
}

// Match-weight policy:
//
// Each matched query term contributes some fraction of its "base" weight
// (`len^2`) depending on how trustworthy that match shape is. The enum methods
// above hold the product policy for each match kind; this helper section just
// provides the fixed-point arithmetic they use.
//
// We use fixed-point multipliers with `256 == 1.0x` so the math stays cheap and
// deterministic. The policy values above are expressed directly in that scale.
const MATCH_WEIGHT_SCALE: u16 = 256;
macro_rules! define_weight_multiplier {
    ($name:ident = $value:expr $(,)?) => {
        const $name: u16 = $value;
        const _: () = assert!($name <= MATCH_WEIGHT_SCALE);
    };
}

const _: () = assert!(MATCH_WEIGHT_SCALE == 256);
define_weight_multiplier!(SUBWORD_PREFIX_WEIGHT_MULTIPLIER = 176);
define_weight_multiplier!(INFIX_SUBSTRING_WEIGHT_MULTIPLIER = 112);
define_weight_multiplier!(SHORT_SUBSEQUENCE_WEIGHT_MULTIPLIER = 48);
define_weight_multiplier!(COMMON_TRANSPOSITION_WEIGHT_MULTIPLIER = 160);
define_weight_multiplier!(REPEATED_CHAR_WEIGHT_MULTIPLIER = 144);
define_weight_multiplier!(INSERTION_OR_DELETION_WEIGHT_MULTIPLIER = 128);
define_weight_multiplier!(SUBSTITUTION_WEIGHT_MULTIPLIER = 112);
define_weight_multiplier!(MULTI_EDIT_WEIGHT_MULTIPLIER = 96);
define_weight_multiplier!(SUBSEQUENCE_WEIGHT_MULTIPLIER = 96);
define_weight_multiplier!(SHORT_COMMON_TRANSPOSITION_WEIGHT_MULTIPLIER = 96);
define_weight_multiplier!(SHORT_REPEATED_CHAR_WEIGHT_MULTIPLIER = 80);
define_weight_multiplier!(SHORT_INSERTION_OR_DELETION_WEIGHT_MULTIPLIER = 64);
define_weight_multiplier!(SHORT_SUBSTITUTION_WEIGHT_MULTIPLIER = 48);
define_weight_multiplier!(SHORT_MULTI_EDIT_WEIGHT_MULTIPLIER = 32);

// When aggregating match-class quality across multiple query terms, we use a
// weighted average but clamp how much it can exceed the weakest matched term.
// This preserves the signal that "one bad term should still matter" without
// letting a single weak term completely dominate a good multi-word match.
const MATCH_CLASS_WORST_CASE_SLACK: u8 = 64;

fn scaled_match_weight(base_weight: u16, multiplier: u16) -> u16 {
    if base_weight == 0 {
        return 0;
    }

    ((base_weight as u32 * multiplier as u32 + (MATCH_WEIGHT_SCALE as u32 / 2))
        / MATCH_WEIGHT_SCALE as u32)
        .max(1) as u16
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum LiteralMatch {
    #[default]
    None,
    Substring,
    ContentPrefix,
}

#[derive(Debug, Clone, Copy, Default)]
struct ExactnessSignals {
    literal_match: LiteralMatch,
    content_prefix: bool,
    anchored_sequence: bool,
    query_substring: bool,
    all_exact: bool,
    all_zero_cost: bool,
    any_zero_cost: bool,
}

#[derive(Debug, Clone, Copy)]
struct QualitySignals {
    query_word_count: usize,
    total_query_weight: u64,
    words_matched_weight: u64,
    prefix_preference_score: u8,
    exactness: ExactnessSignals,
    match_class_score: u8,
    span_stats: Option<MatchSpanStats>,
}

impl QualitySignals {
    fn quality_tier(self) -> QualityTier {
        compute_quality_tier(
            self.query_word_count,
            self.total_query_weight,
            self.words_matched_weight,
            self.exactness,
            self.span_stats,
        )
    }

    fn quality_detail(self) -> QualityDetail {
        compute_quality_detail(
            self.prefix_preference_score,
            self.match_class_score,
            self.total_query_weight,
            self.words_matched_weight,
            self.exactness,
            self.span_stats,
        )
    }
}

#[derive(Debug)]
struct RankingBreakdown {
    quality_signals: QualitySignals,
    recency_bucket: RecencyBucket,
}

impl RankingBreakdown {
    fn into_bucket_score(self, timestamp: i64) -> BucketScore {
        BucketScore {
            quality_tier: self.quality_signals.quality_tier(),
            recency_bucket: self.recency_bucket,
            quality_detail: self.quality_signals.quality_detail(),
            recency: timestamp,
        }
    }
}

fn build_ranking_breakdown(ctx: &ScoringContext<'_>) -> RankingBreakdown {
    let word_matches = match_query_words(ctx.document, ctx.query);
    let quality_signals = compute_document_quality_signals(
        ctx.document,
        ctx.query,
        ctx.prefix_preference,
        &word_matches,
    );

    RankingBreakdown {
        quality_signals,
        recency_bucket: compute_recency_bucket(ctx.timestamp, ctx.now),
    }
}

#[cfg(feature = "perf-log")]
fn build_ranking_breakdown_with_perf(
    ctx: &ScoringContext<'_>,
) -> (RankingBreakdown, RankingPerfBreakdown) {
    let match_start = Instant::now();
    let (word_matches, mut perf) = match_query_words_with_perf(ctx.document, ctx.query);
    perf.match_query_words_ns = match_start.elapsed().as_nanos() as u64;

    let quality_start = Instant::now();
    let (quality_signals, exactness_ns) = compute_document_quality_signals_with_perf(
        ctx.document,
        ctx.query,
        ctx.prefix_preference,
        &word_matches,
    );
    perf.quality_signals_ns = quality_start.elapsed().as_nanos() as u64;
    perf.exactness_ns = exactness_ns;

    (
        RankingBreakdown {
            quality_signals,
            recency_bucket: compute_recency_bucket(ctx.timestamp, ctx.now),
        },
        perf,
    )
}

/// Compute the bucket score for a candidate document.
///
/// The prepared document in `ctx` should be built once per candidate and reused across
/// matching and quality scoring. Large documents automatically take a cheaper fast path
/// that avoids the full small-document fuzzy pipeline.
pub fn compute_bucket_score(ctx: &ScoringContext<'_>) -> BucketScore {
    if ctx.query.tokens.is_empty() {
        return BucketScore {
            quality_tier: QualityTier::NoMatch,
            recency_bucket: compute_recency_bucket(ctx.timestamp, ctx.now),
            quality_detail: QualityDetail::default(),
            recency: ctx.timestamp,
        };
    }

    build_ranking_breakdown(ctx).into_bucket_score(ctx.timestamp)
}

#[cfg(feature = "perf-log")]
pub(crate) fn compute_bucket_score_with_perf(
    ctx: &ScoringContext<'_>,
) -> (BucketScore, RankingPerfBreakdown) {
    if ctx.query.tokens.is_empty() {
        return (
            BucketScore {
                quality_tier: QualityTier::NoMatch,
                recency_bucket: compute_recency_bucket(ctx.timestamp, ctx.now),
                quality_detail: QualityDetail::default(),
                recency: ctx.timestamp,
            },
            RankingPerfBreakdown::default(),
        );
    }

    let (breakdown, perf) = build_ranking_breakdown_with_perf(ctx);
    (breakdown.into_bucket_score(ctx.timestamp), perf)
}

#[derive(Debug, Clone, Copy)]
struct MatchSpanStats {
    matched_count: usize,
    all_matched: bool,
    in_sequence: bool,
    span: usize,
}

fn compute_match_span_stats(word_matches: &[WordMatch]) -> Option<MatchSpanStats> {
    let matched: Vec<&WordMatch> = word_matches
        .iter()
        .filter(|m| !matches!(m.state, WordMatchState::Unmatched))
        .collect();
    if matched.is_empty() {
        return None;
    }

    let min_pos = matched
        .iter()
        .filter_map(|m| m.doc_word_pos())
        .min()
        .unwrap_or(0);
    let max_pos = matched
        .iter()
        .filter_map(|m| m.doc_word_pos())
        .max()
        .unwrap_or(0);
    let span = max_pos.saturating_sub(min_pos) + 1;
    let all_matched = word_matches
        .iter()
        .all(|m| !matches!(m.state, WordMatchState::Unmatched));

    let mut prev_pos = None;
    let mut in_sequence = true;
    for wm in word_matches {
        let Some(doc_word_pos) = wm.doc_word_pos() else {
            continue;
        };
        if let Some(prev) = prev_pos {
            if doc_word_pos <= prev {
                in_sequence = false;
                break;
            }
        }
        prev_pos = Some(doc_word_pos);
    }

    Some(MatchSpanStats {
        matched_count: matched.len(),
        all_matched,
        in_sequence,
        span,
    })
}

// A single long term can fill a u16. Widen each weight before summing
// so partial matches keep their correct share of the query.
fn total_query_weight(word_matches: &[WordMatch]) -> u64 {
    word_matches.iter().map(|m| u64::from(m.query_weight)).sum()
}

fn words_matched_weight(word_matches: &[WordMatch]) -> u64 {
    word_matches
        .iter()
        .map(|m| u64::from(m.matched_weight()))
        .sum()
}

fn build_quality_signals(
    word_matches: &[WordMatch],
    total_query_weight: u64,
    prefix_preference_score: u8,
    exactness: ExactnessSignals,
) -> QualitySignals {
    QualitySignals {
        query_word_count: word_matches.len(),
        total_query_weight,
        words_matched_weight: words_matched_weight(word_matches),
        prefix_preference_score,
        exactness,
        match_class_score: compute_match_class_score(word_matches),
        span_stats: compute_match_span_stats(word_matches),
    }
}

fn has_single_word_content_prefix(word_matches: &[WordMatch]) -> bool {
    let [word_match] = word_matches else {
        return false;
    };

    matches!(
        word_match.state,
        WordMatchState::Exact { doc_word_pos: 0 } | WordMatchState::Prefix { doc_word_pos: 0 }
    )
}

fn compute_fast_quality_signals(
    document: &PreparedDocument<'_>,
    query: &PreparedQuery,
    prefix_preference_score: u8,
    word_matches: &[WordMatch],
) -> QualitySignals {
    let mut exactness = match query.literal_sequence() {
        None => alignment_exactness_signals(word_matches),
        Some(_) => compute_exactness_signals(document, query, word_matches),
    };
    exactness.content_prefix |= has_single_word_content_prefix(word_matches);

    build_quality_signals(
        word_matches,
        total_query_weight(word_matches),
        prefix_preference_score,
        exactness,
    )
}

enum DocumentQualityPlan {
    Fast(QualitySignals),
    Detailed { prefix_preference_score: u8 },
}

fn plan_document_quality_signals(
    document: &PreparedDocument<'_>,
    query: &PreparedQuery,
    prefix_preference: Option<PrefixPreferenceQuery<'_>>,
    word_matches: &[WordMatch],
) -> DocumentQualityPlan {
    let prefix_preference_score =
        compute_prefix_preference_score_case_insensitive(document, prefix_preference);

    if let PreparedDocument::LargeFast(_) = document {
        return DocumentQualityPlan::Fast(compute_fast_quality_signals(
            document,
            query,
            prefix_preference_score,
            word_matches,
        ));
    }

    DocumentQualityPlan::Detailed {
        prefix_preference_score,
    }
}

fn compute_document_quality_signals(
    document: &PreparedDocument<'_>,
    query: &PreparedQuery,
    prefix_preference: Option<PrefixPreferenceQuery<'_>>,
    word_matches: &[WordMatch],
) -> QualitySignals {
    match plan_document_quality_signals(document, query, prefix_preference, word_matches) {
        DocumentQualityPlan::Fast(signals) => signals,
        DocumentQualityPlan::Detailed {
            prefix_preference_score,
        } => {
            let exactness = compute_exactness_signals(document, query, word_matches);
            build_quality_signals(
                word_matches,
                total_query_weight(word_matches),
                prefix_preference_score,
                exactness,
            )
        }
    }
}

#[cfg(feature = "perf-log")]
fn compute_document_quality_signals_with_perf(
    document: &PreparedDocument<'_>,
    query: &PreparedQuery,
    prefix_preference: Option<PrefixPreferenceQuery<'_>>,
    word_matches: &[WordMatch],
) -> (QualitySignals, u64) {
    match plan_document_quality_signals(document, query, prefix_preference, word_matches) {
        DocumentQualityPlan::Fast(signals) => (signals, 0),
        DocumentQualityPlan::Detailed {
            prefix_preference_score,
        } => {
            let exactness_start = Instant::now();
            let exactness = compute_exactness_signals(document, query, word_matches);
            let exactness_ns = exactness_start.elapsed().as_nanos() as u64;

            (
                build_quality_signals(
                    word_matches,
                    total_query_weight(word_matches),
                    prefix_preference_score,
                    exactness,
                ),
                exactness_ns,
            )
        }
    }
}

fn compute_alignment_quality_signals(
    word_matches: &[WordMatch],
    total_query_weight: u64,
) -> QualitySignals {
    build_quality_signals(
        word_matches,
        total_query_weight,
        0,
        alignment_exactness_signals(word_matches),
    )
}

fn compute_match_class_score(word_matches: &[WordMatch]) -> u8 {
    let mut total_weight = 0u64;
    let mut weighted_sum = 0u64;
    let mut worst: Option<u8> = None;

    for word_match in word_matches
        .iter()
        .filter(|m| !matches!(m.state, WordMatchState::Unmatched))
    {
        let weight = u64::from(word_match.query_weight.max(1));
        let score = word_match.match_class_score();
        total_weight += weight;
        weighted_sum += weight * u64::from(score);
        worst = Some(match worst {
            Some(current) => current.min(score),
            None => score,
        });
    }

    let Some(worst_score) = worst else {
        return 0;
    };
    let weighted_avg = if total_weight == 0 {
        worst_score
    } else {
        (weighted_sum / total_weight) as u8
    };
    weighted_avg.min(worst_score.saturating_add(MATCH_CLASS_WORST_CASE_SLACK))
}

/// For each query word, find the best-matching document word.
/// When `fast_mode` is true (for large documents), only exact and prefix matching
/// is used, skipping expensive fuzzy edit distance and subsequence matching.
#[cfg_attr(not(feature = "perf-log"), allow(dead_code))]
enum MatchQueryPlan {
    SingleFast {
        word_match: WordMatch,
        #[cfg(feature = "perf-log")]
        raw_candidate_count: usize,
    },
    Aligned {
        defaults: Vec<WordMatch>,
        candidate_lists: Vec<Vec<WordMatch>>,
        #[cfg(feature = "perf-log")]
        raw_candidate_count: usize,
        #[cfg(feature = "perf-log")]
        trimmed_candidate_count: usize,
    },
}

fn build_match_query_plan(
    document: &PreparedDocument<'_>,
    query: &PreparedQuery,
) -> MatchQueryPlan {
    if let (PreparedDocument::LargeFast(document), [token]) = (document, query.tokens.as_slice()) {
        let (word_match, raw_candidate_count) = match_single_query_word_fast_with_count(
            document,
            &token.raw,
            &token.folded,
            prefix_match_for_query_word(1, 0, query.last_word_is_prefix()),
        );
        #[cfg(not(feature = "perf-log"))]
        let _ = raw_candidate_count;
        return MatchQueryPlan::SingleFast {
            word_match,
            #[cfg(feature = "perf-log")]
            raw_candidate_count,
        };
    }

    let defaults: Vec<WordMatch> = query
        .tokens
        .iter()
        .map(|token| WordMatch::unmatched(&token.raw))
        .collect();

    let mut raw_candidate_count = 0usize;
    let mut trimmed_candidate_count = 0usize;
    let candidate_lists: Vec<Vec<WordMatch>> = query
        .tokens
        .iter()
        .enumerate()
        .map(|(index, token)| {
            let prefix_match =
                prefix_match_for_query_word(query.tokens.len(), index, query.last_word_is_prefix());
            let (candidates, raw_count) =
                collect_match_candidates(&token.raw, &token.folded, document, prefix_match);
            raw_candidate_count += raw_count;
            trimmed_candidate_count += candidates.len();
            candidates
        })
        .collect();

    MatchQueryPlan::Aligned {
        defaults,
        candidate_lists,
        #[cfg(feature = "perf-log")]
        raw_candidate_count,
        #[cfg(feature = "perf-log")]
        trimmed_candidate_count,
    }
}

fn match_query_words(document: &PreparedDocument<'_>, query: &PreparedQuery) -> Vec<WordMatch> {
    match build_match_query_plan(document, query) {
        MatchQueryPlan::SingleFast { word_match, .. } => vec![word_match],
        MatchQueryPlan::Aligned {
            defaults,
            candidate_lists,
            ..
        } => choose_best_alignment(&candidate_lists, &defaults),
    }
}

#[cfg(feature = "perf-log")]
fn match_query_words_with_perf(
    document: &PreparedDocument<'_>,
    query: &PreparedQuery,
) -> (Vec<WordMatch>, RankingPerfBreakdown) {
    let collect_start = Instant::now();
    let plan = build_match_query_plan(document, query);
    let collect_candidates_ns = collect_start.elapsed().as_nanos() as u64;

    match plan {
        MatchQueryPlan::SingleFast {
            word_match,
            raw_candidate_count,
        } => (
            vec![word_match],
            RankingPerfBreakdown {
                doc_word_count: document.token_count(),
                query_word_count: 1,
                raw_candidate_count,
                trimmed_candidate_count: usize::from(!matches!(
                    word_match.state,
                    WordMatchState::Unmatched
                )),
                collect_candidates_ns,
                alignment_ns: 0,
                ..RankingPerfBreakdown::default()
            },
        ),
        MatchQueryPlan::Aligned {
            defaults,
            candidate_lists,
            raw_candidate_count,
            trimmed_candidate_count,
        } => {
            let alignment_start = Instant::now();
            let word_matches = choose_best_alignment(&candidate_lists, &defaults);
            let alignment_ns = alignment_start.elapsed().as_nanos() as u64;

            (
                word_matches,
                RankingPerfBreakdown {
                    doc_word_count: document.token_count(),
                    query_word_count: query.tokens.len(),
                    raw_candidate_count,
                    trimmed_candidate_count,
                    collect_candidates_ns,
                    alignment_ns,
                    ..RankingPerfBreakdown::default()
                },
            )
        }
    }
}

fn base_match_weight(qw: &str) -> u16 {
    if is_word_token(qw) {
        let bytes = u16::try_from(qw.len()).unwrap_or(u16::MAX);
        bytes.saturating_mul(bytes)
    } else {
        0
    }
}

fn match_single_query_word_fast_with_count(
    document: &LargeFastPreparedDocument<'_>,
    query_word: &str,
    query_word_folded: &str,
    prefix_match: PrefixMatch,
) -> (WordMatch, usize) {
    let mut raw_candidate_count = 0usize;
    let mut best_exact = None;
    let mut best_prefix = None;

    document.for_each_token(|dpos, doc_token| {
        let Some(candidate) = classify_fast_match_candidate(
            query_word,
            query_word_folded,
            doc_token,
            dpos,
            prefix_match,
        ) else {
            return true;
        };

        raw_candidate_count += 1;
        match candidate.state {
            WordMatchState::Exact { .. } => {
                best_exact = Some(candidate);
                false
            }
            WordMatchState::Prefix { .. } => {
                best_prefix.get_or_insert(candidate);
                true
            }
            WordMatchState::Unmatched
            | WordMatchState::SubwordPrefix { .. }
            | WordMatchState::InfixSubstring { .. }
            | WordMatchState::Fuzzy { .. }
            | WordMatchState::Subsequence { .. } => true,
        }
    });

    if let Some(best_exact) = best_exact {
        return (best_exact, raw_candidate_count);
    }

    (
        best_prefix.unwrap_or_else(|| WordMatch::unmatched(query_word)),
        raw_candidate_count,
    )
}

fn collect_match_candidates(
    query_word: &str,
    query_word_folded: &str,
    document: &PreparedDocument<'_>,
    prefix_match: PrefixMatch,
) -> (Vec<WordMatch>, usize) {
    collect_match_candidates_impl(query_word, query_word_folded, document, prefix_match)
}

fn collect_match_candidates_impl(
    query_word: &str,
    query_word_folded: &str,
    document: &PreparedDocument<'_>,
    prefix_match: PrefixMatch,
) -> (Vec<WordMatch>, usize) {
    let candidates: Vec<WordMatch> = match document {
        PreparedDocument::Small(doc) => (0..doc.token_spans.len())
            .filter_map(|dpos| {
                let dw_raw = doc.raw_token(dpos);
                let dw_folded = doc.folded_token(dpos);
                let wmk = does_word_match(query_word_folded, dw_folded, dw_raw, prefix_match);
                match wmk {
                    WordMatchKind::Exact => Some(WordMatch::exact(query_word, dpos)),
                    WordMatchKind::Prefix { .. } => Some(WordMatch::prefix(query_word, dpos)),
                    WordMatchKind::SubwordPrefix { .. } => {
                        Some(WordMatch::subword_prefix(query_word, dpos))
                    }
                    WordMatchKind::InfixSubstring { .. } => {
                        Some(WordMatch::infix_substring(query_word, dpos))
                    }
                    WordMatchKind::Fuzzy(dist) => Some(WordMatch::fuzzy(
                        query_word,
                        dpos,
                        dist,
                        classify_fuzzy_typo(query_word_folded, dw_folded, dist),
                    )),
                    WordMatchKind::Subsequence(gaps) => {
                        Some(WordMatch::subsequence(query_word, dpos, gaps))
                    }
                    WordMatchKind::None => None,
                }
            })
            .collect(),
        PreparedDocument::LargeFast(document) => {
            let mut candidates = Vec::new();
            document.for_each_token(|dpos, doc_token| {
                if let Some(candidate) = classify_fast_match_candidate(
                    query_word,
                    query_word_folded,
                    doc_token,
                    dpos,
                    prefix_match,
                ) {
                    candidates.push(candidate);
                }
                true
            });
            candidates
        }
    };

    let raw_candidate_count = candidates.len();
    (trim_match_candidates(candidates), raw_candidate_count)
}

fn classify_fast_match_candidate(
    query_word: &str,
    query_word_folded: &str,
    document_token: &str,
    doc_word_pos: usize,
    prefix_match: PrefixMatch,
) -> Option<WordMatch> {
    match does_word_match_fast_raw(query_word_folded, document_token, prefix_match) {
        WordMatchKind::Exact => Some(WordMatch::exact(query_word, doc_word_pos)),
        WordMatchKind::Prefix { .. } => Some(WordMatch::prefix(query_word, doc_word_pos)),
        WordMatchKind::None => None,
        WordMatchKind::SubwordPrefix { .. }
        | WordMatchKind::InfixSubstring { .. }
        | WordMatchKind::Fuzzy(_)
        | WordMatchKind::Subsequence(_) => None,
    }
}

fn classify_fuzzy_typo(query: &str, target: &str, dist: u8) -> TypoClass {
    match classify_fuzzy_edit(query, target, dist) {
        FuzzyEditKind::CommonTransposition => TypoClass::CommonTransposition,
        FuzzyEditKind::RepeatedCharEdit => TypoClass::RepeatedCharEdit,
        FuzzyEditKind::InsertionOrDeletion => TypoClass::InsertionOrDeletion,
        FuzzyEditKind::Substitution => TypoClass::Substitution,
        FuzzyEditKind::MultiEdit => TypoClass::MultiEdit,
    }
}

/// Compute proximity score from matched word positions.
#[cfg(test)]
fn compute_proximity(word_matches: &[WordMatch]) -> u16 {
    let matched: Vec<&WordMatch> = word_matches
        .iter()
        .filter(|m| !matches!(m.state, WordMatchState::Unmatched))
        .collect();
    if matched.len() < 2 {
        return u16::MAX;
    }

    let mut total_distance: u32 = 0;
    let mut prev_matched: Option<usize> = None;

    for wm in word_matches {
        if let Some(doc_word_pos) = wm.doc_word_pos() {
            if let Some(prev_pos) = prev_matched {
                if doc_word_pos > prev_pos {
                    total_distance += (doc_word_pos - prev_pos) as u32;
                } else {
                    total_distance += (prev_pos - doc_word_pos) as u32 + 5;
                }
            }
            prev_matched = Some(doc_word_pos);
        }
    }

    u16::MAX.saturating_sub(total_distance.min(u16::MAX as u32) as u16)
}

fn compute_prefix_preference_score_case_insensitive(
    document: &PreparedDocument<'_>,
    prefix_preference: Option<PrefixPreferenceQuery<'_>>,
) -> u8 {
    match prefix_preference {
        Some(PrefixPreferenceQuery {
            raw_query_folded, ..
        }) if document.starts_with_case_insensitive(raw_query_folded) => 3,
        Some(PrefixPreferenceQuery {
            raw_query_folded, ..
        }) if document.contains_case_insensitive(raw_query_folded) => 2,
        Some(PrefixPreferenceQuery {
            stripped_query_folded,
            ..
        }) if document.starts_with_case_insensitive(stripped_query_folded) => 1,
        _ => 0,
    }
}

fn starts_with_ignore_ascii_case(content: &str, needle_lower: &str) -> bool {
    if !needle_lower.is_ascii() {
        return false;
    }

    let bytes = content.as_bytes();
    let needle = needle_lower.as_bytes();
    bytes.len() >= needle.len() && bytes[..needle.len()].eq_ignore_ascii_case(needle)
}

fn contains_ignore_ascii_case(content: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if !needle_lower.is_ascii() {
        return false;
    }

    let haystack = content.as_bytes();
    let needle = needle_lower.as_bytes();
    if needle.len() > haystack.len() {
        return false;
    }

    let first_lower = needle[0];
    let first_upper = first_lower.to_ascii_uppercase();
    let last_start = haystack.len() - needle.len();

    for start in 0..=last_start {
        let first = haystack[start];
        if (first == first_lower || first == first_upper)
            && haystack[start..start + needle.len()].eq_ignore_ascii_case(needle)
        {
            return true;
        }
    }

    false
}

/// Compute explicit exactness signals for the matched query terms.
fn compute_exactness_signals(
    document: &PreparedDocument<'_>,
    query: &PreparedQuery,
    word_matches: &[WordMatch],
) -> ExactnessSignals {
    let full_query = &query.folded_text;
    let content_prefix =
        !full_query.is_empty() && document.starts_with_case_insensitive(full_query);
    let query_substring = !full_query.is_empty() && document.contains_case_insensitive(full_query);
    let literal_match = match query.literal_sequence() {
        Some(_) if content_prefix => LiteralMatch::ContentPrefix,
        Some(_) if query_substring => LiteralMatch::Substring,
        Some(_) | None => LiteralMatch::None,
    };

    let matched: Vec<&WordMatch> = word_matches
        .iter()
        .filter(|m| !matches!(m.state, WordMatchState::Unmatched))
        .collect();
    if matched.is_empty() {
        return ExactnessSignals {
            literal_match,
            content_prefix,
            query_substring,
            ..ExactnessSignals::default()
        };
    }

    let all_matched = word_matches
        .iter()
        .all(|m| !matches!(m.state, WordMatchState::Unmatched));
    let all_exact = matched
        .iter()
        .all(|m| matches!(m.state, WordMatchState::Exact { .. }));
    let all_zero_cost = matched.iter().all(|m| m.edit_distance() == 0);
    let any_zero_cost = matched.iter().any(|m| m.edit_distance() == 0);

    let anchored_sequence = if all_matched && word_matches.len() > 1 {
        match word_matches[0].state {
            WordMatchState::Exact { doc_word_pos } | WordMatchState::Prefix { doc_word_pos }
                if doc_word_pos == 0 =>
            {
                word_matches
                    .windows(2)
                    .all(|w| match (w[0].doc_word_pos(), w[1].doc_word_pos()) {
                        (Some(left), Some(right)) => right > left,
                        _ => false,
                    })
            }
            _ => false,
        }
    } else {
        false
    };

    ExactnessSignals {
        literal_match,
        content_prefix,
        anchored_sequence,
        query_substring,
        all_exact,
        all_zero_cost,
        any_zero_cost,
    }
}

/// Compute exactness score (0-6 scale) from explicit exactness signals.
#[cfg(test)]
fn compute_exactness(content: &str, query_words: &[&str], word_matches: &[WordMatch]) -> u8 {
    let document = prepare_document_for_ranking(content);
    let query = PreparedQuery::new(&query_words.join(" "));
    compute_exactness_signals(&document, &query, word_matches)
        .band()
        .score()
}

#[cfg(test)]
mod tests {
    use super::matching::TokenMatchSpan;
    use super::*;

    /// Helper: compute bucket score from raw content (handles folding/tokenization).
    fn score(
        content: &str,
        query_words: &[&str],
        last_word_is_prefix: bool,
        prefix_preference: Option<PrefixPreferenceQuery<'_>>,
        timestamp: i64,
        now: i64,
    ) -> BucketScore {
        let document = prepare_document_for_ranking(content);
        let mut raw_query = query_words.join(" ");
        if !last_word_is_prefix && !raw_query.is_empty() {
            raw_query.push(' ');
        }
        let query = PreparedQuery::new(&raw_query);

        compute_bucket_score(&ScoringContext {
            document: &document,
            query: &query,
            prefix_preference,
            timestamp,
            now,
        })
    }

    fn score_raw_query(content: &str, query: &str, timestamp: i64, now: i64) -> BucketScore {
        let document = prepare_document_for_ranking(content);
        let query = PreparedQuery::new(query);

        compute_bucket_score(&ScoringContext {
            document: &document,
            query: &query,
            prefix_preference: None,
            timestamp,
            now,
        })
    }

    fn dwm(query_word: &str, doc_word: &str, prefix_match: PrefixMatch) -> WordMatchKind {
        does_word_match(
            &fold_str(query_word),
            &fold_str(doc_word),
            doc_word,
            prefix_match,
        )
    }

    fn prefix_match(min_query_chars: usize) -> PrefixMatch {
        PrefixMatch::Enabled { min_query_chars }
    }

    fn span(start: usize, len: usize) -> TokenMatchSpan {
        TokenMatchSpan { start, len }
    }

    fn match_words(
        query_words: &[&str],
        doc_words: &[&str],
        last_word_is_prefix: bool,
    ) -> Vec<WordMatch> {
        let content = doc_words.join(" ");
        let document = prepare_document_for_ranking(&content);
        let mut raw_query = query_words.join(" ");
        if !last_word_is_prefix && !raw_query.is_empty() {
            raw_query.push(' ');
        }
        let query = PreparedQuery::new(&raw_query);
        match_query_words(&document, &query)
    }

    fn wm_unmatched(query_word: &str) -> WordMatch {
        WordMatch::unmatched(query_word)
    }

    fn wm_exact(query_word: &str, doc_word_pos: usize) -> WordMatch {
        WordMatch::exact(query_word, doc_word_pos)
    }

    fn wm_prefix(query_word: &str, doc_word_pos: usize) -> WordMatch {
        WordMatch::prefix(query_word, doc_word_pos)
    }

    fn wm_subword_prefix(query_word: &str, doc_word_pos: usize) -> WordMatch {
        WordMatch::subword_prefix(query_word, doc_word_pos)
    }

    fn wm_infix(query_word: &str, doc_word_pos: usize) -> WordMatch {
        WordMatch::infix_substring(query_word, doc_word_pos)
    }

    fn wm_fuzzy(
        query_word: &str,
        doc_word_pos: usize,
        edit_dist: u8,
        typo_class: TypoClass,
    ) -> WordMatch {
        WordMatch::fuzzy(query_word, doc_word_pos, edit_dist, typo_class)
    }

    fn wm_subsequence(query_word: &str, doc_word_pos: usize, gaps: u8) -> WordMatch {
        WordMatch::subsequence(query_word, doc_word_pos, gaps)
    }

    // ── edit_distance_bounded tests ──────────────────────────────

    #[test]
    fn test_edit_distance_exact() {
        assert_eq!(edit_distance_bounded("hello", "hello", 2), Some(0));
    }

    #[test]
    fn test_edit_distance_one_deletion() {
        assert_eq!(edit_distance_bounded("riversde", "riverside", 1), Some(1));
    }

    #[test]
    fn test_edit_distance_one_substitution() {
        assert_eq!(edit_distance_bounded("hello", "hallo", 1), Some(1));
    }

    #[test]
    fn test_edit_distance_exceeds_threshold() {
        assert_eq!(edit_distance_bounded("hello", "world", 2), None);
    }

    #[test]
    fn test_edit_distance_length_prune() {
        assert_eq!(edit_distance_bounded("hi", "hello!", 2), None);
    }

    #[test]
    fn test_edit_distance_empty_strings() {
        assert_eq!(edit_distance_bounded("", "", 0), Some(0));
        assert_eq!(edit_distance_bounded("ab", "", 2), Some(2));
        assert_eq!(edit_distance_bounded("abc", "", 2), None);
    }

    #[test]
    fn test_edit_distance_two_edits() {
        assert_eq!(edit_distance_bounded("rivrsid", "riverside", 2), Some(2));
    }

    #[test]
    fn test_edit_distance_transposition() {
        // Adjacent swap counts as 1 edit with Damerau-Levenshtein
        assert_eq!(edit_distance_bounded("improt", "import", 1), Some(1));
        assert_eq!(edit_distance_bounded("teh", "the", 1), Some(1));
        assert_eq!(edit_distance_bounded("recieve", "receive", 1), Some(1));
    }

    #[test]
    fn test_edit_distance_first_char_penalty() {
        // First-char mismatch adds +1 penalty: "cat"→"bat" = DL 1 + penalty 1 = 2
        assert_eq!(edit_distance_bounded("cat", "bat", 1), None);
        assert_eq!(edit_distance_bounded("cat", "bat", 2), Some(2));
        // Interior typo with same first char: "cat"→"cot" = DL 1, no penalty
        assert_eq!(edit_distance_bounded("cat", "cot", 1), Some(1));
    }

    #[test]
    fn test_edit_distance_first_char_transposition_exempt() {
        // First-two-char transposition is exempt from penalty: "hte"→"the"
        assert_eq!(edit_distance_bounded("hte", "the", 1), Some(1));
        // But non-transposition first-char mismatch is penalized: "bhe"→"the"
        assert_eq!(edit_distance_bounded("bhe", "the", 1), None);
    }

    // ── subsequence_match tests ───────────────────────────────────

    #[test]
    fn test_subsequence_one_skip() {
        // "helo" in "hello": h-e-l match, then extra 'l' breaks contiguity, then o
        assert_eq!(subsequence_match("helo", "hello"), Some(1));
    }

    #[test]
    fn test_subsequence_contiguous() {
        // "hell" in "hello": h-e-l-l all contiguous
        assert_eq!(subsequence_match("hell", "hello"), Some(0));
    }

    #[test]
    fn test_subsequence_with_gaps() {
        // "impt" in "import": i-m-p contiguous, then gap (o,r), then t
        assert_eq!(subsequence_match("impt", "import"), Some(1));
    }

    #[test]
    fn test_subsequence_too_short() {
        assert_eq!(subsequence_match("ab", "abc"), None);
        // 3 chars also too short now
        assert_eq!(subsequence_match("abc", "abdc"), None);
    }

    #[test]
    fn test_subsequence_low_coverage() {
        // 3 chars vs 7 = 43% < 50%
        assert_eq!(subsequence_match("abc", "abcdefg"), None);
    }

    #[test]
    fn test_subsequence_not_found() {
        assert_eq!(subsequence_match("xyz", "hello"), None);
    }

    #[test]
    fn test_subsequence_equal_length() {
        // Same length → should be exact match territory, not subsequence
        assert_eq!(subsequence_match("abc", "abc"), None);
    }

    #[test]
    fn test_subsequence_first_char_must_match() {
        // "url" in "curl" — first chars differ, rejected
        assert_eq!(subsequence_match("url", "curl"), None);
        // "port" in "import" — first chars differ, rejected
        assert_eq!(subsequence_match("port", "import"), None);
    }

    // ── max_edit_distance tests ──────────────────────────────────

    #[test]
    fn test_max_edit_distance_graduation() {
        assert_eq!(max_edit_distance(1), 0);
        assert_eq!(max_edit_distance(2), 0);
        assert_eq!(max_edit_distance(3), 1);
        assert_eq!(max_edit_distance(4), 1);
        assert_eq!(max_edit_distance(5), 1);
        assert_eq!(max_edit_distance(8), 1);
        assert_eq!(max_edit_distance(9), 2);
        assert_eq!(max_edit_distance(15), 2);
    }

    // ── does_word_match tests ────────────────────────────────────

    #[test]
    fn test_does_word_match_exact() {
        assert_eq!(
            dwm("hello", "hello", PrefixMatch::Disabled),
            WordMatchKind::Exact
        );
    }

    #[test]
    fn test_does_word_match_prefix() {
        assert_eq!(
            dwm("cl", "clipkitty", prefix_match(2)),
            WordMatchKind::Prefix { span: span(0, 2) }
        );
        assert_eq!(
            dwm("cl", "clipkitty", PrefixMatch::Disabled),
            WordMatchKind::None
        );
        // Single char prefix not allowed (< 2 chars)
        assert_eq!(dwm("c", "clipkitty", prefix_match(2)), WordMatchKind::None);
    }

    #[test]
    fn test_does_word_match_prefix_allows_single_char_when_requested() {
        assert_eq!(
            dwm("c", "clipkitty", prefix_match(1)),
            WordMatchKind::Prefix { span: span(0, 1) }
        );
    }

    #[test]
    fn test_does_word_match_subword_prefix() {
        assert_eq!(
            dwm("code", "responseCode", PrefixMatch::Disabled),
            WordMatchKind::SubwordPrefix { span: span(8, 4) }
        );
        assert_eq!(
            dwm("server", "HTTPServer", PrefixMatch::Disabled),
            WordMatchKind::SubwordPrefix { span: span(4, 6) }
        );
    }

    #[test]
    fn test_does_word_match_infix_substring() {
        assert_eq!(
            dwm("port", "import", PrefixMatch::Disabled),
            WordMatchKind::InfixSubstring { span: span(2, 4) }
        );
        assert_eq!(
            dwm("auth", "oauth", PrefixMatch::Disabled),
            WordMatchKind::InfixSubstring { span: span(1, 4) }
        );
        assert_eq!(
            dwm("997", "911396997", PrefixMatch::Disabled),
            WordMatchKind::InfixSubstring { span: span(6, 3) }
        );
    }

    #[test]
    fn test_does_word_match_fuzzy() {
        // "riversde" (8 chars) -> max_dist 1
        assert_eq!(
            dwm("riversde", "riverside", PrefixMatch::Disabled),
            WordMatchKind::Fuzzy(1)
        );
        // "improt" (6 chars) -> max_dist 1, transposition counts as 1
        assert_eq!(
            dwm("improt", "import", PrefixMatch::Disabled),
            WordMatchKind::Fuzzy(1)
        );
        // Short word transpositions (3-4 chars)
        assert_eq!(
            dwm("teh", "the", PrefixMatch::Disabled),
            WordMatchKind::Fuzzy(1)
        );
        assert_eq!(
            dwm("form", "from", PrefixMatch::Disabled),
            WordMatchKind::Fuzzy(1)
        );
        assert_eq!(
            dwm("adn", "and", PrefixMatch::Disabled),
            WordMatchKind::Fuzzy(1)
        );
        assert_eq!(
            dwm("tst", "test", PrefixMatch::Disabled),
            WordMatchKind::Fuzzy(1)
        );
        // Short substitutions are too noisy to treat as common typos.
        assert_eq!(
            dwm("tha", "the", PrefixMatch::Disabled),
            WordMatchKind::None
        );
        // Numeric tokens do not use fuzzy matching.
        assert_eq!(
            dwm("997", "979", PrefixMatch::Disabled),
            WordMatchKind::None
        );
        // Alphanumeric identifier-ish tokens can still use fuzzy matching.
        assert_eq!(
            dwm("sha256", "sha265", PrefixMatch::Disabled),
            WordMatchKind::Fuzzy(1)
        );
        // But short alphanumeric substitutions are still too noisy.
        assert_eq!(
            dwm("a1c", "abc", PrefixMatch::Disabled),
            WordMatchKind::None
        );
        // First-char mismatch penalty prevents false positives
        assert_eq!(
            dwm("bat", "cat", PrefixMatch::Disabled),
            WordMatchKind::None
        );
        assert_eq!(
            dwm("rat", "cat", PrefixMatch::Disabled),
            WordMatchKind::None
        );
        // 2-char words still get no fuzzy
        assert_eq!(dwm("te", "the", PrefixMatch::Disabled), WordMatchKind::None);
    }

    #[test]
    fn test_does_word_match_subsequence() {
        // "helo" (4 chars) -> fuzzy wins: edit_distance("helo","hello")=1
        assert_eq!(
            dwm("helo", "hello", PrefixMatch::Disabled),
            WordMatchKind::Fuzzy(1)
        );
        // "impt" (4 chars) -> len diff 2 exceeds max_dist 1, falls to subsequence
        assert_eq!(
            dwm("impt", "import", PrefixMatch::Disabled),
            WordMatchKind::Subsequence(1)
        );
        // "cls" (3 chars) -> too short for both fuzzy and subsequence now
        assert_eq!(
            dwm("cls", "class", PrefixMatch::Disabled),
            WordMatchKind::None
        );
        // Too short for subsequence (<= 3 chars)
        assert_eq!(dwm("ab", "abc", PrefixMatch::Disabled), WordMatchKind::None);
        // Coverage too low: 3 chars vs 7 char target (43% < 50%)
        assert_eq!(
            dwm("abc", "abcdefg", PrefixMatch::Disabled),
            WordMatchKind::None
        );
        // Fuzzy takes priority over subsequence when both could match
        // "imprt" (5 chars) has edit_distance 1 to "import", so fuzzy wins
        assert_eq!(
            dwm("imprt", "import", PrefixMatch::Disabled),
            WordMatchKind::Fuzzy(1)
        );
    }

    // ── match_query_words tests ──────────────────────────────────

    #[test]
    fn test_match_exact() {
        let doc_words = vec!["hello", "world"];
        let matches = match_words(&["hello"], &doc_words, false);
        assert_eq!(matches.len(), 1);
        assert!(matches!(matches[0].state, WordMatchState::Exact { .. }));
        assert_eq!(matches[0].edit_distance(), 0);
    }

    #[test]
    fn test_match_prefix_last_word() {
        let doc_words = vec!["clipkitty"];
        let matches = match_words(&["cl"], &doc_words, true);
        assert_eq!(matches.len(), 1);
        assert!(matches!(matches[0].state, WordMatchState::Prefix { .. }));
        assert_eq!(matches[0].edit_distance(), 0);
    }

    #[test]
    fn test_match_single_char_prefix_last_word_when_query_has_prior_words() {
        let doc_words = vec!["recent", "changes", "to", "highlighting"];
        let matches = match_words(&["recent", "changes", "to", "h"], &doc_words, true);

        assert_eq!(matches.len(), 4);
        assert!(matches!(matches[3].state, WordMatchState::Prefix { .. }));
        assert_eq!(matches[3].edit_distance(), 0);
    }

    #[test]
    fn test_match_prefix_non_final_word_three_chars() {
        let doc_words = vec!["clipboard", "manager"];
        let matches = match_words(&["clip", "man"], &doc_words, true);
        assert!(matches!(matches[0].state, WordMatchState::Prefix { .. }));
        assert!(matches!(matches[1].state, WordMatchState::Prefix { .. }));
        assert_eq!(matches[0].doc_word_pos(), Some(0));
        assert_eq!(matches[1].doc_word_pos(), Some(1));
    }

    #[test]
    fn test_match_prefix_non_final_word_too_short() {
        // NON_FINAL_PREFIX_MIN_QUERY_CHARS: 1-2 char completed words stay unmatched
        let doc_words = vec!["clipkitty", "hello"];
        let matches = match_words(&["cl", "hello"], &doc_words, true);
        assert!(matches!(matches[0].state, WordMatchState::Unmatched));
        assert!(matches!(matches[1].state, WordMatchState::Exact { .. }));
    }

    #[test]
    fn test_match_fuzzy() {
        let doc_words = vec!["riverside", "park"];
        let matches = match_words(&["riversde"], &doc_words, false);
        assert!(matches!(matches[0].state, WordMatchState::Fuzzy { .. }));
        assert_eq!(matches[0].edit_distance(), 1);
    }

    #[test]
    fn test_match_fuzzy_short_word() {
        // "helo" (4 chars) matches "hello" via fuzzy (edit distance 1)
        let doc_words = vec!["hello"];
        let matches = match_words(&["helo"], &doc_words, false);
        assert!(matches!(matches[0].state, WordMatchState::Fuzzy { .. }));
        assert_eq!(matches[0].edit_distance(), 1);
    }

    #[test]
    fn test_match_transposition_short_word() {
        // "teh" (3 chars) matches "the" via fuzzy (transposition = 1 edit)
        let doc_words = vec!["the", "quick"];
        let matches = match_words(&["teh"], &doc_words, false);
        assert!(matches!(matches[0].state, WordMatchState::Fuzzy { .. }));
        assert_eq!(matches[0].edit_distance(), 1);
    }

    #[test]
    fn test_match_subword_prefix() {
        let doc_words = vec!["responseCode"];
        let matches = match_words(&["code"], &doc_words, false);
        assert!(matches!(
            matches[0].state,
            WordMatchState::SubwordPrefix { .. }
        ));
    }

    #[test]
    fn test_match_infix_substring() {
        let doc_words = vec!["import"];
        let matches = match_words(&["port"], &doc_words, false);
        assert!(matches!(
            matches[0].state,
            WordMatchState::InfixSubstring { .. }
        ));
    }

    #[test]
    fn test_match_multi_word() {
        let doc_words = vec!["hello", "beautiful", "world"];
        let matches = match_words(&["hello", "world"], &doc_words, false);
        assert!(!matches!(matches[0].state, WordMatchState::Unmatched));
        assert!(!matches!(matches[1].state, WordMatchState::Unmatched));
        assert_eq!(matches[0].doc_word_pos(), Some(0));
        assert_eq!(matches[1].doc_word_pos(), Some(2));
    }

    #[test]
    fn test_match_repeated_query_words_require_distinct_doc_occurrences() {
        let doc_words = vec!["hello", "world"];
        let matches = match_words(&["hello", "hello"], &doc_words, false);
        assert!(!matches!(matches[0].state, WordMatchState::Unmatched));
        assert!(
            matches!(matches[1].state, WordMatchState::Unmatched),
            "A repeated query token should not reuse the same document token"
        );
    }

    #[test]
    fn test_match_prefers_best_global_alignment_over_earliest_exact_occurrences() {
        let doc_words = vec!["alpha", "noise", "noise", "noise", "beta", "alpha", "beta"];
        let matches = match_words(&["alpha", "beta"], &doc_words, false);
        assert_eq!(
            matches[0].doc_word_pos(),
            Some(5),
            "Should use the tighter trailing cluster"
        );
        assert_eq!(
            matches[1].doc_word_pos(),
            Some(6),
            "Should use the tighter trailing cluster"
        );
    }

    #[test]
    fn test_large_fast_single_word_prefers_exact_over_prefix() {
        let filler = "noise ".repeat((LARGE_DOC_THRESHOLD_BYTES / 6) + 32);
        let content = format!("{filler} errorlog {filler} error");
        let document = prepare_document_for_ranking(&content);
        assert!(matches!(document, PreparedDocument::LargeFast(_)));

        let query = PreparedQuery::new("error");
        let matches = match_query_words(&document, &query);
        assert!(matches!(matches[0].state, WordMatchState::Exact { .. }));
    }

    #[test]
    fn test_large_fast_single_word_content_prefix_beats_later_exact_match() {
        let now = 1700000000i64;
        let filler = "noise ".repeat((LARGE_DOC_THRESHOLD_BYTES / 6) + 64);
        let content_prefix = format!("error {filler}");
        let later_exact = format!("{filler}error");

        assert!(matches!(
            prepare_document_for_ranking(&content_prefix),
            PreparedDocument::LargeFast(_)
        ));
        assert!(matches!(
            prepare_document_for_ranking(&later_exact),
            PreparedDocument::LargeFast(_)
        ));

        let prefix_score = score(&content_prefix, &["error"], false, None, now - 3600, now);
        let later_score = score(&later_exact, &["error"], false, None, now - 3600, now);

        assert!(
            prefix_score > later_score,
            "Large-doc fast mode should still reward a single-word content-prefix hit"
        );
    }

    #[test]
    fn test_large_fast_unicode_exact_match() {
        let filler = "данные ".repeat((LARGE_DOC_THRESHOLD_BYTES / "данные ".len()) + 32);
        let content = format!("{filler} ошибка {filler}");
        let document = prepare_document_for_ranking(&content);
        assert!(matches!(document, PreparedDocument::LargeFast(_)));

        let query = PreparedQuery::new("ошибка ");
        let matches = match_query_words(&document, &query);
        assert!(matches!(matches[0].state, WordMatchState::Exact { .. }));
    }

    #[test]
    fn test_large_fast_unicode_last_word_prefix_match() {
        let filler = "данные ".repeat((LARGE_DOC_THRESHOLD_BYTES / "данные ".len()) + 32);
        let content = format!("{filler} ошибках {filler}");
        let document = prepare_document_for_ranking(&content);
        assert!(matches!(document, PreparedDocument::LargeFast(_)));

        let query = PreparedQuery::new("ошиб");
        let matches = match_query_words(&document, &query);
        assert!(matches!(matches[0].state, WordMatchState::Prefix { .. }));
    }

    // ── compute_proximity tests ──────────────────────────────────

    #[test]
    fn test_proximity_adjacent() {
        let matches = vec![wm_exact("hello", 0), wm_exact("world", 1)];
        assert_eq!(compute_proximity(&matches), u16::MAX - 1);
    }

    #[test]
    fn test_proximity_gap() {
        let matches = vec![wm_exact("hello", 0), wm_exact("world", 5)];
        assert_eq!(compute_proximity(&matches), u16::MAX - 5);
    }

    #[test]
    fn test_proximity_single_word() {
        let matches = vec![wm_exact("hello", 3)];
        assert_eq!(compute_proximity(&matches), u16::MAX);
    }

    #[test]
    fn test_proximity_unmatched_words_skipped() {
        let matches = vec![
            wm_exact("hello", 0),
            wm_unmatched("skip"),
            wm_exact("world", 3),
        ];
        assert_eq!(compute_proximity(&matches), u16::MAX - 3);
    }

    #[test]
    fn test_quality_tier_prefers_dense_matches() {
        let dense = vec![wm_exact("hello", 0), wm_exact("world", 1)];
        let scattered = vec![
            wm_exact("hello", 0),
            wm_exact("world", 8),
            wm_exact("today", 16),
        ];

        let exact_signals = ExactnessSignals {
            all_exact: true,
            all_zero_cost: true,
            any_zero_cost: true,
            ..ExactnessSignals::default()
        };
        let dense_tier =
            compute_quality_tier(2, 75, 50, exact_signals, compute_match_span_stats(&dense));
        let scattered_tier = compute_quality_tier(
            3,
            75,
            75,
            exact_signals,
            compute_match_span_stats(&scattered),
        );
        assert!(dense_tier > scattered_tier);
    }

    // ── compute_exactness tests ──────────────────────────────────

    #[test]
    fn test_exactness_full_substring() {
        // "hello world" starts with "hello world" → level 6
        let matches = vec![wm_exact("hello", 0), wm_exact("world", 1)];
        assert_eq!(
            compute_exactness("hello world", &["hello", "world"], &matches),
            6
        );
    }

    #[test]
    fn test_exactness_all_exact_but_not_substring() {
        // first word at pos 0, forward sequence → level 5
        let matches = vec![wm_exact("hello", 0), wm_exact("world", 2)];
        assert_eq!(
            compute_exactness("hello beautiful world", &["hello", "world"], &matches),
            5
        );
    }

    #[test]
    fn test_exactness_mix_exact_fuzzy() {
        // first word at pos 0 exact, second fuzzy in forward sequence → level 5
        let matches = vec![
            wm_exact("hello", 0),
            wm_fuzzy("world", 1, 1, TypoClass::Substitution),
        ];
        assert_eq!(
            compute_exactness("hello wrld", &["hello", "world"], &matches),
            5
        );
    }

    #[test]
    fn test_exactness_all_prefix() {
        // Multi-word query where both match as prefix (edit_dist 0, is_exact false).
        // First word at pos 0 with edit_dist 0, forward sequence → level 5.
        let matches = vec![wm_prefix("hel", 0), wm_prefix("wor", 1)];
        assert_eq!(
            compute_exactness("hello world", &["hel", "wor"], &matches),
            5
        );
    }

    #[test]
    fn test_exactness_prefix_beats_fuzzy() {
        // Prefix (level 2) should rank above all-fuzzy (level 0)
        let prefix = vec![wm_prefix("hel", 0), wm_prefix("wor", 1)];
        let fuzzy = vec![wm_fuzzy("hello", 0, 1, TypoClass::Substitution)];
        assert!(
            compute_exactness("hello world", &["hel", "wor"], &prefix)
                > compute_exactness("hallo", &["hello"], &fuzzy)
        );
    }

    #[test]
    fn test_exactness_all_fuzzy() {
        let matches = vec![wm_fuzzy("hello", 0, 1, TypoClass::Substitution)];
        assert_eq!(compute_exactness("hallo", &["hello"], &matches), 0);
    }

    #[test]
    fn test_recency_bucket_boundaries() {
        let now = 1700000000i64;
        let last_hour = recency_bucket_last_hour_max_age_secs();
        let last_day = recency_bucket_last_day_max_age_secs();
        let last_week = recency_bucket_last_week_max_age_secs();
        let last_month = recency_bucket_last_month_max_age_secs();
        let last_quarter = recency_bucket_last_quarter_max_age_secs();

        assert_eq!(compute_recency_bucket(now, now), RecencyBucket::LastHour);
        assert_eq!(
            compute_recency_bucket(now - last_hour, now),
            RecencyBucket::LastHour
        );
        assert_eq!(
            compute_recency_bucket(now - (last_hour + 1), now),
            RecencyBucket::LastDay
        );
        assert_eq!(
            compute_recency_bucket(now - last_day, now),
            RecencyBucket::LastDay
        );
        assert_eq!(
            compute_recency_bucket(now - (last_day + 1), now),
            RecencyBucket::LastWeek
        );
        assert_eq!(
            compute_recency_bucket(now - last_week, now),
            RecencyBucket::LastWeek
        );
        assert_eq!(
            compute_recency_bucket(now - (last_week + 1), now),
            RecencyBucket::LastMonth
        );
        assert_eq!(
            compute_recency_bucket(now - last_month, now),
            RecencyBucket::LastMonth
        );
        assert_eq!(
            compute_recency_bucket(now - (last_month + 1), now),
            RecencyBucket::LastQuarter
        );
        assert_eq!(
            compute_recency_bucket(now - last_quarter, now),
            RecencyBucket::LastQuarter
        );
        assert_eq!(
            compute_recency_bucket(now - (last_quarter + 1), now),
            RecencyBucket::Stale
        );
    }

    #[test]
    fn long_query_terms_preserve_full_and_partial_coverage() {
        let first = "a".repeat(200);
        let query = format!("{first} {}", "b".repeat(200));
        let full = score_raw_query(&query, &query, 0, 0);
        let partial = score_raw_query(&first, &query, 0, 0);
        assert_eq!(full.quality_detail.coverage, CoverageBand::Full);
        assert_eq!(partial.quality_detail.coverage, CoverageBand::Weak);
    }

    #[test]
    fn match_class_average_handles_large_weighted_sums() {
        let word = "a".repeat(256);
        let matched = wm_exact(&word, 0);
        let matches = vec![matched; 300];
        assert_eq!(
            compute_match_class_score(&matches),
            matched.match_class_score()
        );
        assert_eq!(base_match_weight(&"x".repeat(65_536)), u16::MAX);
    }

    #[test]
    fn test_match_class_score_uses_weighted_average_with_worst_case_clamp() {
        let mixed = vec![
            wm_exact("encyclopedia", 0),
            wm_subsequence("hello", 3, 2),
            wm_exact("documentation", 5),
        ];

        assert_eq!(
            compute_match_class_score(&mixed),
            TypoClass::Subsequence
                .match_class_score()
                .saturating_add(MATCH_CLASS_WORST_CASE_SLACK)
        );
    }

    #[test]
    fn test_common_transposition_keeps_more_match_weight_than_substitution() {
        let transposition = wm_fuzzy("teh", 0, 1, TypoClass::CommonTransposition);
        let substitution = wm_fuzzy("teh", 0, 1, TypoClass::Substitution);

        assert!(transposition.matched_weight() > substitution.matched_weight());
    }

    #[test]
    fn test_subword_prefix_keeps_more_match_weight_than_raw_infix() {
        let subword = wm_subword_prefix("code", 0);
        let infix = wm_infix("code", 0);

        assert!(subword.matched_weight() > infix.matched_weight());
        assert!(subword.match_class_score() > infix.match_class_score());
    }

    // ── bucket score ordering tests ──────────────────────────────

    #[test]
    fn test_symbol_bearing_literal_sequences_are_structural_quality() {
        let now = 1_700_000_000i64;

        let path_prefix = score_raw_query(
            "/unit-testing-best-practices",
            "/unit",
            now - 30 * 86_400,
            now,
        );
        assert_eq!(path_prefix.quality_tier, QualityTier::ContentPrefix);
        assert_eq!(
            path_prefix.quality_detail.phrase_shape,
            PhraseShapeBand::ContentPrefix
        );

        let embedded_annotation = score_raw_query(
            "class Example @RunWith(JUnit4::class)",
            "@runwith",
            now - 30 * 86_400,
            now,
        );
        assert_eq!(embedded_annotation.quality_tier, QualityTier::Dense);
        assert_eq!(
            embedded_annotation.quality_detail.phrase_shape,
            PhraseShapeBand::QuerySubstring
        );

        let punctuation_only =
            score_raw_query("https://example.com", "://", now - 30 * 86_400, now);
        assert_eq!(punctuation_only.quality_tier, QualityTier::Dense);
        assert_eq!(
            punctuation_only.quality_detail.phrase_shape,
            PhraseShapeBand::QuerySubstring
        );
    }

    #[test]
    fn test_literal_symbol_sequence_beats_newer_word_only_match() {
        let now = 1_700_000_000i64;
        let literal = score_raw_query(
            "notes /unit-testing-best-practices",
            "/unit",
            now - 30 * 86_400,
            now,
        );
        let word_only = score_raw_query("United Kingdom", "/unit", now, now);

        assert!(literal > word_only);
        assert_eq!(literal.quality_tier, QualityTier::Dense);
        assert_eq!(word_only.quality_tier, QualityTier::Basic);
    }

    #[test]
    fn test_long_important_term_can_beat_multiple_short_terms() {
        let now = 1700000000i64;
        let long_term = score(
            "encyclopedia",
            &["encyclopedia", "to", "be", "or"],
            false,
            None,
            now - 3600,
            now,
        );
        let short_terms = score(
            "to be or",
            &["encyclopedia", "to", "be", "or"],
            false,
            None,
            now - 3600,
            now,
        );
        assert!(
            long_term > short_terms,
            "A single long, important term should outrank several short terms"
        );
    }

    #[test]
    fn test_exact_phrase_can_beat_scattered_full_coverage() {
        let now = 1700000000i64;
        let exact_phrase = score(
            "hello world",
            &["hello", "world", "today"],
            false,
            None,
            now,
            now,
        );
        let scattered_full = score(
            "hello unrelated unrelated unrelated world unrelated unrelated unrelated today",
            &["hello", "world", "today"],
            false,
            None,
            now,
            now,
        );
        assert!(
            exact_phrase > scattered_full,
            "A dense exact phrase should beat scattered full coverage"
        );
    }

    #[test]
    fn test_recency_dominates_typo() {
        let now = 1700000000i64;
        // Typo match from now vs exact match from 10 days ago
        let typo_new = score("riversde park", &["riverside"], false, None, now, now);
        let exact_old = score(
            "riverside park",
            &["riverside"],
            false,
            None,
            now - 864000,
            now,
        );
        assert_eq!(typo_new.quality_tier, exact_old.quality_tier);
        assert!(
            typo_new > exact_old,
            "Recent fuzzy match should beat old exact match"
        );
    }

    #[test]
    fn test_typo_dominates_within_same_recency() {
        let now = 1700000000i64;
        // Both items from the same time — typo should break the tie
        let exact = score(
            "riverside park",
            &["riverside"],
            false,
            None,
            now - 3600,
            now,
        );
        let typo = score(
            "riversde park",
            &["riverside"],
            false,
            None,
            now - 3600,
            now,
        );
        assert!(
            exact > typo,
            "Exact match should beat fuzzy at equal recency"
        );
    }

    #[test]
    fn test_single_word_prefix_beats_slightly_newer_fuzzy_match() {
        let now = 1700000000i64;
        let older_prefix = score("claude", &["cla"], true, None, now - 60, now);
        let newer_fuzzy = score("cli", &["cla"], true, None, now, now);
        assert!(
            older_prefix > newer_fuzzy,
            "A strong single-word prefix should beat a slightly newer fuzzy near-match"
        );
    }

    #[test]
    fn test_content_prefix_beats_moderately_newer_word_prefix() {
        let now = 1700000000i64;
        let older_content_prefix = score("claude notes", &["cla"], true, None, now - 600, now);
        let newer_word_prefix = score("say claude notes", &["cla"], true, None, now - 180, now);
        assert!(
            older_content_prefix > newer_word_prefix,
            "Across a moderate age gap, content-prefix should beat a newer non-initial word-prefix match"
        );
    }

    #[test]
    fn test_recent_word_prefix_beats_ancient_content_prefix() {
        let now = 1700000000i64;
        let ancient_content_prefix =
            score("claude notes", &["cla"], true, None, now - 60 * 86400, now);
        let recent_word_prefix = score("say claude notes", &["cla"], true, None, now - 600, now);
        assert!(
            recent_word_prefix > ancient_content_prefix,
            "Across a massive age gap, recency should beat the stronger content-prefix match"
        );
    }

    #[test]
    fn test_word_prefix_beats_moderately_newer_infix_substring() {
        let now = 1700000000i64;
        let older_word_prefix = score("portal notes", &["port"], true, None, now - 600, now);
        let newer_infix = score("import notes", &["port"], true, None, now - 180, now);
        assert!(
            older_word_prefix > newer_infix,
            "Across a moderate age gap, word-prefix should beat a newer raw infix substring"
        );
    }

    #[test]
    fn test_subword_prefix_beats_moderately_newer_infix_substring() {
        let now = 1700000000i64;
        let older_subword = score("responseCode", &["code"], true, None, now - 600, now);
        let newer_infix = score("barcode", &["code"], true, None, now - 180, now);
        assert!(
            older_subword > newer_infix,
            "Across a moderate age gap, subword-prefix should beat a newer raw infix substring"
        );
    }

    #[test]
    fn test_fresh_prefix_phrase_beats_stale_infix_phrase() {
        let now = 1700000000i64;
        let fresh_prefix = score(
            "category review draft",
            &["cat", "review"],
            true,
            None,
            now - 300,
            now,
        );
        let stale_infix = score(
            "concatenated review output",
            &["cat", "review"],
            true,
            None,
            now - 60 * 86400,
            now,
        );
        assert!(
            fresh_prefix > stale_infix,
            "A fresh non-final-prefix phrase should beat a stale infix phrase"
        );

        let equal_infix = score(
            "concatenated review output",
            &["cat", "review"],
            true,
            None,
            now - 300,
            now,
        );
        assert!(
            fresh_prefix > equal_infix,
            "At equal recency, a non-final word-prefix should beat a mid-word infix"
        );
    }

    #[test]
    fn test_word_start_fragment_ranks_at_least_as_well_as_midword_fragment() {
        let now = 1700000000i64;
        let word_start = score(
            "clipboard manager settings",
            &["clip", "man"],
            true,
            None,
            now - 300,
            now,
        );
        let mid_word = score(
            "clipboard manager settings",
            &["lip", "man"],
            true,
            None,
            now - 300,
            now,
        );
        assert!(
            word_start >= mid_word,
            "A word-start fragment should rank at least as well as a same-length mid-word fragment"
        );
    }

    #[test]
    fn test_recent_infix_substring_beats_ancient_word_prefix() {
        let now = 1700000000i64;
        let ancient_word_prefix =
            score("portal notes", &["port"], true, None, now - 60 * 86400, now);
        let recent_infix = score("import notes", &["port"], true, None, now - 180, now);
        assert!(
            recent_infix > ancient_word_prefix,
            "Across a massive age gap, recency should still beat the stronger word-prefix match"
        );
    }

    #[test]
    fn test_infix_substring_beats_moderately_newer_typo_match() {
        let now = 1700000000i64;
        let older_infix = score("import config", &["port"], true, None, now - 600, now);
        let newer_typo = score("pory config", &["port"], true, None, now - 180, now);
        assert!(
            older_infix > newer_typo,
            "Across a moderate age gap, zero-edit infix substring should beat a newer typo match"
        );
    }

    #[test]
    fn test_light_typo_beats_moderately_newer_infix_substring() {
        let now = 1700000000i64;
        let older_light_typo = score("the", &["teh"], true, None, now - 600, now);
        let newer_infix = score("import config", &["port"], true, None, now - 180, now);
        assert!(
            older_light_typo > newer_infix,
            "Across a moderate age gap, a common transposition should beat a newer raw infix substring"
        );
    }

    #[test]
    fn test_repeated_char_typo_beats_moderately_newer_infix_substring() {
        let now = 1700000000i64;
        let older_repeated_char = score("hello", &["helllo"], true, None, now - 600, now);
        let newer_infix = score("import config", &["port"], true, None, now - 180, now);
        assert!(
            older_repeated_char > newer_infix,
            "Across a moderate age gap, a repeated-char typo should beat a newer raw infix substring"
        );
    }

    #[test]
    fn test_exact_short_typo_beats_slightly_newer_common_transposition() {
        let now = 1700000000i64;
        let older_exact = score("teh", &["teh"], true, None, now - 60, now);
        let newer_transposition = score("the", &["teh"], true, None, now, now);
        assert!(
            older_exact > newer_transposition,
            "Within roughly the same recency, the literal query should beat a recent transposition match"
        );
    }

    #[test]
    fn test_exact_match_beats_moderately_newer_typo_match() {
        let now = 1700000000i64;
        let older_exact = score("the", &["the"], false, None, now - 600, now);
        let newer_typo = score("teh", &["the"], false, None, now - 180, now);
        assert!(
            older_exact > newer_typo,
            "Across a moderate age gap, exact match quality should beat a newer typo match"
        );
    }

    #[test]
    fn test_recent_common_transposition_beats_ancient_exact_typo() {
        let now = 1700000000i64;
        let ancient_exact = score("teh", &["teh"], true, None, now - 864000, now);
        let recent_transposition = score("the", &["teh"], true, None, now, now);
        assert!(
            recent_transposition > ancient_exact,
            "A recent common transposition should still beat an ancient literal typo"
        );
    }

    #[test]
    fn test_recent_typo_beats_ancient_exact_match() {
        let now = 1700000000i64;
        let ancient_exact = score("the", &["the"], false, None, now - 90 * 86400, now);
        let recent_typo = score("teh", &["the"], false, None, now - 180, now);
        assert!(
            recent_typo > ancient_exact,
            "Across a massive age gap, recency should beat the stronger exact match"
        );
    }

    #[test]
    fn test_recency_breaks_ties_when_structure_equal() {
        let now = 1700000000i64;
        // Same structure and same word quality - recency should break the tie.
        let recent = score(
            "hello world alpha",
            &["hello", "world"],
            false,
            None,
            now - 1800,
            now,
        );
        let old = score(
            "hello world beta",
            &["hello", "world"],
            false,
            None,
            now - 864000,
            now,
        );
        assert_eq!(recent.quality_tier, old.quality_tier);
        assert!(
            recent > old,
            "Recent item should win when structure and words are equal"
        );
    }

    #[test]
    fn test_recency_breaks_ties_when_only_proximity_differs_inside_same_band() {
        let now = 1700000000i64;
        let newer_farther = score(
            "hello alpha beta gamma delta world",
            &["hello", "world"],
            false,
            None,
            now - 60,
            now,
        );
        let older_closer = score(
            "hello alpha beta gamma world",
            &["hello", "world"],
            false,
            None,
            now - 600,
            now,
        );

        assert_eq!(newer_farther.quality_tier, older_closer.quality_tier);
        assert_eq!(newer_farther.quality_detail, older_closer.quality_detail);
        assert!(
            newer_farther > older_closer,
            "Within the same coarse quality band, recency should beat tiny proximity differences"
        );
    }

    #[test]
    fn test_phrase_quality_can_beat_small_recency_gap() {
        let now = 1700000000i64;
        let older_phrase = score(
            "hello world",
            &["hello", "world"],
            false,
            None,
            now - 30,
            now,
        );
        let newer_reversed = score("world hello", &["hello", "world"], false, None, now, now);
        assert!(older_phrase.quality_tier > newer_reversed.quality_tier);
        assert!(
            older_phrase > newer_reversed,
            "A high-quality phrase should beat a slightly newer reversed match"
        );
    }

    #[test]
    fn test_exact_query_phrase_beats_scattered_repeated_terms() {
        let now = 1700000000i64;
        let long_scattered = r###"#!/usr/bin/env python3
"""Reproducible offline evaluation of strategy recovery.

Measures how well a learned dictionary's atoms recover the ground-truth
attack strategies. Two ground-truth definitions are supported:

  centroid  (primary, fully offline, deterministic)
      Each strategy is the L2-normalized mean of its labeled member-skill
      embeddings. Labels come from the `strategy` field of the prepared
      attacks, joined to skills via example_id. No API calls.

  seed      (cross-check, needs Gemini API)
      Each strategy is the embedding of its "<name>: <description>" text
      from the 27-strategies JSON. Matches the original report methodology.

Recovery for a strategy = max cosine similarity from its ground-truth vector
to any learned atom. We report coverage at thresholds, mean/min similarity,
how many distinct strategies are the best match for >=1 atom (unique mapped),
and redundancy (atoms per uniquely-mapped strategy).

    # Deflated (discriminative) space: project out the shared global mean
    # direction, computed from the run's own skill embeddings.
    mean_dir = X.mean(axis=0)
    centroids_def = deflate(centroids, mean_dir)
    atoms_def = deflate(atoms, mean_dir)

    # sims[i, j] = cosine(strategy_i, atom_j)
    best_per_strategy = sims.max(axis=1)  # recovery of each strategy
    best_strategy_per_atom = sims.argmax(axis=0)  # which strategy each atom is closest to
"""###;
        let exact_phrase = r###"learning optimizes all the atoms freely. With k=50, you let the algorithm pick all 50 atoms to minimize
  reconstruction error however it wants.

  Your colleague instead"###;

        let scattered_score = score(long_scattered, &["the", "atom"], true, None, now, now);
        let exact_phrase_score = score(exact_phrase, &["the", "atom"], true, None, now, now);

        assert_eq!(scattered_score.quality_tier, QualityTier::Basic);
        assert_eq!(exact_phrase_score.quality_tier, QualityTier::Dense);
        assert!(
            exact_phrase_score > scattered_score,
            "phrase-like 'the atom' match should beat scattered/repeated atom mentions; \
             phrase={exact_phrase_score:?} scattered={scattered_score:?}"
        );
    }

    #[test]
    fn test_proximity_inversion_penalty() {
        // Forward order: distance = 2 - 0 = 2
        let forward = vec![wm_exact("hello", 0), wm_exact("world", 2)];
        // Reverse order: distance = (0 - 2) + 5 penalty = 7
        let reversed = vec![wm_exact("hello", 2), wm_exact("world", 0)];
        assert_eq!(compute_proximity(&forward), u16::MAX - 2);
        assert_eq!(compute_proximity(&reversed), u16::MAX - 7);
        assert!(
            compute_proximity(&forward) > compute_proximity(&reversed),
            "Forward order should score higher than reversed"
        );
    }

    #[test]
    fn test_full_bucket_score_integration() {
        let now = 1700000000i64;
        let s = score("hello world", &["hello", "world"], false, None, now, now);
        assert_eq!(s.quality_tier, QualityTier::ContentPrefix);
        assert_eq!(
            s.quality_detail,
            QualityDetail {
                prefix_preference: PrefixPreferenceBand::None,
                match_class: MatchClassBand::Exact,
                coverage: CoverageBand::Full,
                phrase_shape: PhraseShapeBand::ContentPrefix,
            }
        );
    }

    // ── new exactness level 6 & 5 tests ─────────────────────────

    #[test]
    fn test_exactness_prefix_of_content() {
        // "hello wo" is a prefix of "hello world foo" → level 6
        let matches = vec![wm_exact("hello", 0), wm_prefix("wo", 1)];
        assert_eq!(
            compute_exactness("hello world foo", &["hello", "wo"], &matches),
            6
        );
    }

    #[test]
    fn test_exactness_prefix_of_content_single_word() {
        // "hel" is a prefix of "hello world" → level 6
        let matches = vec![wm_prefix("hel", 0)];
        assert_eq!(compute_exactness("hello world", &["hel"], &matches), 6);
    }

    #[test]
    fn test_exactness_first_word_anchored_sequence() {
        // first word exact at pos 0, second fuzzy at pos 1 → level 5
        let matches = vec![
            wm_exact("hello", 0),
            wm_fuzzy("world", 1, 1, TypoClass::CommonTransposition),
        ];
        assert_eq!(
            compute_exactness("hello wrold foo", &["hello", "world"], &matches),
            5
        );
    }

    #[test]
    fn test_exactness_first_word_not_at_start() {
        // first word matches but not at pos 0 → falls through to lower level
        let matches = vec![wm_exact("hello", 1), wm_exact("world", 2)];
        // "hello world" is not a substring of "say hello world" when query is ["hello", "world"]
        // Wait — it IS a substring. Use a query that won't be a substring.
        assert_eq!(
            compute_exactness("say hello beautiful world", &["hello", "world"], &matches),
            3
        );
    }

    #[test]
    fn test_exactness_anchored_but_wrong_order() {
        // first word at pos 0 but words out of order → falls through to level 3 (all exact)
        let matches = vec![
            wm_exact("hello", 0),
            wm_exact("beautiful", 2),
            wm_exact("world", 1),
        ];
        // words go 0, 2, 1 — not strictly forward, and "hello beautiful world" is not a substring
        assert_eq!(
            compute_exactness(
                "hello world beautiful",
                &["hello", "beautiful", "world"],
                &matches
            ),
            3
        );
    }
}
