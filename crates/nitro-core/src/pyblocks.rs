// Splitting a Python source file into top-level BLOCKS, so that "did this file
// change" can be answered per-region instead of per-file.
//
// WHY BLOCKS AND NOT LINES. The obvious way to use per-test line coverage is to
// hash each executed line's text and ask whether every line a test executed is
// still present somewhere in the file. That is unsound, and the failure is the
// exact one this project exists to prevent. Given
//
//     def add(a, b):
//         return a + b
//
// a test covering both lines records both hashes. Insert a line:
//
//     def add(a, b):
//         print("boom")
//         return a + b
//
// Both recorded line hashes are still present, so a line-set comparison reports
// "nothing this test depends on changed" -- while the function it calls now does
// something else. Inserting a statement into a function an agent is working on is
// not an exotic edit, it is the most common edit there is. So line granularity is
// the wrong unit: what a test depends on is not the individual lines it executed
// but the whole region those lines live in, because anything inserted into that
// region executes too.
//
// A block is one construct: a line that starts a logical line, plus every line up
// to (not including) the next construct at the same indentation, with trailing
// blank/comment lines trimmed off. So one `def` (nested functions and all), or one
// module-level statement, is one block. That is the same unit pytest-testmon
// fingerprints, arrived at without an AST because this side of nitro is Rust and
// must not depend on being able to import the project.
//
// A `class` is the one construct that is NOT one block. Its body runs at
// class-definition time -- at import, i.e. during pytest collection -- so it is
// module-level code that happens to be indented, and it is split exactly the way
// the module is: the class's own statements (field defaults, `Enum` members,
// method decorators, the header itself) become module-level blocks, and each
// method becomes its own definition block. Treating a class as a single definition
// block was a real under-selection bug, found in review: class-level code was then
// attributed to NOTHING -- no test executes those lines, and definition blocks are
// excluded from the preamble by construction -- so a class constant could change
// and select zero tests.
//
// WHAT A TEST DEPENDS ON, per file it covers (see `FileBlocks::dependency_for`):
//
//   1. Every DEFINITION block containing at least one line the test executed.
//      Anything inserted into, deleted from, or edited in that block changes its
//      hash.
//   2. EVERY module-level block -- everything that is not a `def`, at any
//      indentation: top-level statements, decorator lines, `if __name__ == ...`
//      guards, and every statement in every class body. This code runs at import,
//      which for most projects happens during pytest COLLECTION, before any test's
//      coverage context is open, so no test is ever attributed those lines.
//      Without this clause, editing a module or class constant would select
//      nothing -- silent under-selection, and a regression against the whole-file
//      comparison this replaces.
//   3. The file's SHAPE: the ordered sequence of block header lines. This catches
//      what a set comparison structurally cannot -- a block being ADDED (a new
//      `def add` at the end of the file shadowing the one a test calls), removed,
//      reordered, or having its header edited (a changed signature). Every
//      recorded hash still being present would otherwise read as "unchanged".
//
// A test is then unaffected by a change to a file exactly when that dependency
// set is still a SUBSET of the hashes the file currently offers
// (`FileBlocks::available_hashes`). Comparison is by content identity, never by
// position, so a block that merely moved is still recognised as the same block.
//
// EVERY UNCERTAINTY IS A TAINT. `analyze` returns `None` -- meaning "no block data
// for this file", which callers must treat as "select every test covering it,
// exactly as before this module existed" -- for anything it cannot classify with
// confidence: invalid UTF-8, an unterminated string, unbalanced brackets, an
// indented line where only a top-level one is legal. There is no attempt to
// recover, because a mis-parsed file produces mis-attributed blocks, and a
// mis-attributed block is a test that silently does not run.

use std::collections::HashSet;

/// One construct: a `def`, a module-level statement, or one statement of a class
/// body. See the module comment for why a `class` is several of these rather than
/// one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// 1-based, inclusive. The header line.
    pub start_line: u32,
    /// 1-based, inclusive, AFTER trailing blank/comment lines are trimmed. A
    /// block can therefore be a single line even when blank lines follow it.
    pub end_line: u32,
    /// BLAKE3 over the block's own text. Position-independent by construction:
    /// nothing about where the block sits in the file is hashed.
    pub hash: String,
    /// `def`/`async def` only. Everything else -- plain statements, imports,
    /// decorator lines, `if __name__` guards, and every statement of a class body
    /// including the class header -- runs at import and is therefore depended on
    /// by every test covering the file (see the module comment). A `class` is
    /// never itself a definition block; it is split into its parts.
    pub is_definition: bool,
    /// The `def`'s name, for definition blocks whose header parses as one.
    /// Purely presentational -- selection and hashing never read it; it exists so
    /// a failure can be attributed to "your change to `parse_config`" rather than
    /// to an opaque block hash. `None` for non-definition blocks and for any
    /// header this cannot be confidently read from.
    pub name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FileBlocks {
    /// In file order, non-overlapping -- which is what lets a line be resolved to
    /// its block by binary search.
    pub blocks: Vec<Block>,
    /// BLAKE3 over the ordered header lines of every block.
    pub shape_hash: String,
    /// ONE hash standing for everything EVERY test covering this file depends on:
    /// the shape, plus every module-level block (including every class body's own
    /// statements), in order.
    ///
    /// Semantically this is just clauses 2 and 3 of the module comment folded
    /// together, and folding them is safe because a test depends on all of them
    /// or none: the combined value differs exactly when at least one component
    /// does. It exists for size. Stored per test per file, those clauses are
    /// identical for all of a file's tests, and `arrow/parser.py` alone has 749 --
    /// carrying ~30 repeated hashes for each of them grew `.nitro/graph.json`
    /// from 764 KB to 5.2 MB, and the daemon rewrites that file after every run,
    /// which showed up directly as several seconds added to every full run.
    pub preamble_hash: String,
}

impl FileBlocks {
    /// Every hash this file's current content can satisfy. A recorded dependency
    /// is "still present" exactly when it appears here.
    pub fn available_hashes(&self) -> HashSet<String> {
        let mut set: HashSet<String> = self.blocks.iter().map(|b| b.hash.clone()).collect();
        set.insert(self.preamble_hash.clone());
        set
    }

    /// The dependency set to RECORD for a test that executed `covered_lines` in
    /// this file: the preamble (clauses 2 and 3 of the module comment) plus the
    /// definition blocks the test actually executed in (clause 1). Deduplicated
    /// and sorted, so the stored form is deterministic.
    ///
    /// A covered line inside a MODULE-LEVEL block adds nothing -- that block is
    /// already inside `preamble_hash`, which every test depends on regardless.
    ///
    /// `None` when a covered line falls outside every block. That should be
    /// impossible (executable lines always live inside a top-level construct, and
    /// only blank/comment lines are ever trimmed out of one), so reaching it means
    /// the line numbers and the scanned content disagree about what this file is.
    /// Recording a dependency derived from that disagreement could exclude a test
    /// that should run, so nothing is recorded and the file falls back to selecting
    /// every test covering it.
    pub fn dependency_for(&self, covered_lines: &[u32]) -> Option<Vec<String>> {
        let mut deps: HashSet<String> = HashSet::new();
        deps.insert(self.preamble_hash.clone());
        for line in covered_lines {
            let block = self.block_containing(*line)?;
            if block.is_definition {
                deps.insert(block.hash.clone());
            }
        }
        let mut deps: Vec<String> = deps.into_iter().collect();
        deps.sort();
        Some(deps)
    }

    /// The regions of this file that ran at IMPORT time, given the lines coverage
    /// recorded with no test context open. Every test covering the file depends on
    /// these, exactly as it depends on the preamble.
    ///
    /// Module-level and class-level statements are already in the preamble, so what
    /// this adds is DEFINITION blocks whose bodies ran during import -- a function
    /// called by a module-level statement (`X = helper()`), by a class body
    /// (`TIMEOUT = make_default()`), or by a decorator applied at import. Such a
    /// function's body is import-time code that no test executes inside its own
    /// context, so without this nothing depends on it at all.
    ///
    /// A block's own HEADER line is deliberately excluded from the signal. Every
    /// `def` statement in a file executes at import -- that is what defines the
    /// function -- so counting a header would mark every function in every file as
    /// import-executed and collapse selection back to whole-file granularity. Only
    /// a line strictly INSIDE the block means its body actually ran.
    ///
    /// The exception is a single-line definition (`def f(): return 1`), where the
    /// header and the body are the same line and the two cases cannot be told
    /// apart. Those resolve to "import-executed", which over-selects and is the
    /// safe direction.
    pub fn import_regions(&self, import_lines: &[u32]) -> Option<Vec<String>> {
        let mut regions: HashSet<String> = HashSet::new();
        for line in import_lines {
            let block = self.block_containing(*line)?;
            if !block.is_definition {
                continue; // already carried by the preamble
            }
            let is_body_line = *line > block.start_line;
            let is_one_liner = block.start_line == block.end_line;
            if is_body_line || is_one_liner {
                regions.insert(block.hash.clone());
            }
        }
        let mut regions: Vec<String> = regions.into_iter().collect();
        regions.sort();
        Some(regions)
    }

    /// The names of the definition blocks that `covered_lines` executed in and
    /// that a previously recorded dependency set does NOT account for -- i.e. the
    /// functions whose current text differs from anything `old_regions` was
    /// recorded against. This is the "your change to X" half of failure
    /// attribution: a test that just failed executed these lines against THIS
    /// content, and each named block is one the test's pre-edit record has never
    /// seen, so it is new or edited since the test last had its dependencies
    /// recorded.
    ///
    /// Named blocks only. A changed definition whose header could not be read
    /// (`Block::name` is `None`) falls back to a `"line N"` label rather than
    /// being dropped -- an unnamed suspect is still a suspect. Deduplicated and
    /// sorted for deterministic output.
    pub fn changed_definitions(
        &self,
        covered_lines: &[u32],
        old_regions: &[String],
    ) -> Vec<String> {
        let old: HashSet<&String> = old_regions.iter().collect();
        let mut names: HashSet<String> = HashSet::new();
        for line in covered_lines {
            let Some(block) = self.block_containing(*line) else {
                continue;
            };
            if block.is_definition && !old.contains(&block.hash) {
                names.insert(
                    block
                        .name
                        .clone()
                        .unwrap_or_else(|| format!("line {}", block.start_line)),
                );
            }
        }
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort();
        names
    }

    /// Whether this file's module-level code differs from what `old_regions` was
    /// recorded against. The preamble hash covers every non-definition block plus
    /// the file's shape, so its absence from the recorded set means "something
    /// outside any single function changed" -- the other half of attribution when
    /// no changed definition can be named.
    pub fn preamble_changed(&self, old_regions: &[String]) -> bool {
        !old_regions.iter().any(|r| r == &self.preamble_hash)
    }

    /// Binary search, not a scan. A full run on a real repo resolves every covered
    /// line of every test -- hundreds of thousands of lookups against files with
    /// hundreds of blocks -- and a linear scan there is measurable.
    fn block_containing(&self, line: u32) -> Option<&Block> {
        let idx = self
            .blocks
            .binary_search_by(|b| {
                if b.end_line < line {
                    std::cmp::Ordering::Less
                } else if b.start_line > line {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .ok()?;
        self.blocks.get(idx)
    }
}

/// Domain-separated so a block hash can never equal a shape hash by accident --
/// they live in one set together, and a collision between the two would let a
/// changed shape read as satisfied by some block.
fn hash_with_tag(tag: &str, parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(tag.as_bytes());
    hasher.update(&[0]);
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(&[0]);
    }
    hasher.finalize().to_hex().to_string()
}

#[derive(Clone, Copy)]
struct StringState {
    quote: char,
    triple: bool,
}

/// Per-line facts the block splitter needs, produced by one left-to-right pass
/// that understands just enough Python lexing to know what is code.
struct LineState {
    starts_in_string: bool,
    starts_continued: bool,
    /// Blank or a comment, and not the continuation of anything.
    inert: bool,
    /// This line begins a logical line of code, at any indentation.
    logical_start: bool,
    /// Leading-whitespace character count. Only meaningful for a logical start.
    indent: usize,
}

/// True when this line is inert: blank, or a comment, and not the continuation of
/// anything. Trailing runs of these are trimmed off a block, which is what makes
/// appending a comment to the end of a file a no-op for every test in it.
fn is_inert(line: &str, state: &LineState) -> bool {
    if state.starts_in_string || state.starts_continued {
        return false;
    }
    let trimmed = line.trim_start();
    trimmed.is_empty() || trimmed.starts_with('#')
}

/// The first identifier token, for classifying a block header.
fn first_word(line: &str) -> (&str, &str) {
    let rest = line.trim_start();
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    (&rest[..end], &rest[end..])
}

fn is_class_header(header: &str) -> bool {
    first_word(header).0 == "class"
}

fn is_definition_header(header: &str) -> bool {
    let (word, rest) = first_word(header);
    if word == "def" || word == "class" {
        return true;
    }
    if word == "async" {
        return first_word(rest).0 == "def";
    }
    false
}

/// Scans one line, updating the string/bracket/continuation state carried across
/// lines. Returns `false` if the line is not something this scanner can classify,
/// which taints the whole file.
fn scan_line(
    line: &str,
    string_state: &mut Option<StringState>,
    depth: &mut i32,
    continued: &mut bool,
) -> bool {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    let mut backslash_at_eol = false;

    while i < chars.len() {
        if let Some(state) = *string_state {
            let c = chars[i];
            if c == '\\' {
                // A backslash escapes the next character even inside a raw string,
                // as far as TOKENIZING goes -- `r"\""` is one string whose value
                // keeps the backslash. Raw-ness therefore needs no tracking here.
                if i + 1 >= chars.len() {
                    backslash_at_eol = true;
                }
                i += 2;
                continue;
            }
            if c == state.quote {
                if state.triple {
                    if chars.get(i + 1) == Some(&state.quote)
                        && chars.get(i + 2) == Some(&state.quote)
                    {
                        *string_state = None;
                        i += 3;
                        continue;
                    }
                    i += 1;
                    continue;
                }
                *string_state = None;
                i += 1;
                continue;
            }
            i += 1;
            continue;
        }

        let c = chars[i];
        match c {
            // Everything after an unquoted `#` is a comment; no state can change.
            '#' => break,
            '(' | '[' | '{' => {
                *depth += 1;
                i += 1;
            }
            ')' | ']' | '}' => {
                *depth -= 1;
                if *depth < 0 {
                    return false;
                }
                i += 1;
            }
            '\'' | '"' => {
                let triple = chars.get(i + 1) == Some(&c) && chars.get(i + 2) == Some(&c);
                *string_state = Some(StringState { quote: c, triple });
                i += if triple { 3 } else { 1 };
            }
            '\\' if i + 1 == chars.len() => {
                backslash_at_eol = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    // A single-quoted string still open at end of line is a SyntaxError in real
    // Python unless the line ended in a backslash. Treating it as a taint rather
    // than guessing is one of the two nets under the construct this scanner does
    // not model: a PEP 701 f-string nesting the same quote character it is
    // delimited by (`f"{d["k"]}"`, legal from CPython 3.12). Such a line is
    // mis-tokenized as string/code/string; when that leaves an odd number of
    // quotes it lands here, when it exposes a bracket it lands on the depth check
    // above or the EOF check in `analyze`, and when it balances out the wrong
    // opinion is confined to one line inside a block whose boundaries are
    // unaffected. See the `pep701` tests.
    if let Some(state) = *string_state {
        if !state.triple && !backslash_at_eol {
            return false;
        }
    }
    *continued = backslash_at_eol;
    true
}

/// How deep class nesting may go before the file is treated as unclassifiable.
/// Nothing legitimate approaches this; it exists so a pathological file cannot
/// recurse without bound.
const MAX_NESTING: usize = 20;

/// Trims trailing blank/comment lines off a range, so appending a comment after
/// something never changes it.
fn trim_trailing_inert(states: &[LineState], start: usize, end: usize) -> usize {
    let mut end = end;
    while end > start && states[end].inert {
        end -= 1;
    }
    end
}

fn push_block(
    lines: &[&str],
    states: &[LineState],
    start: usize,
    end: usize,
    is_definition: bool,
    out: &mut Vec<Block>,
) {
    let end = trim_trailing_inert(states, start, end);
    let body: Vec<&str> = lines[start..=end].to_vec();
    out.push(Block {
        start_line: (start + 1) as u32,
        end_line: (end + 1) as u32,
        hash: hash_with_tag("block", &body),
        is_definition,
        name: if is_definition {
            definition_name(lines[start])
        } else {
            None
        },
    });
}

/// The name of the `def`/`async def` a definition block's header declares.
/// `None` rather than a guess when the header does not read as one -- a wrong
/// name in a failure attribution is worse than no name.
fn definition_name(header: &str) -> Option<String> {
    let (word, rest) = first_word(header);
    let rest = if word == "async" { rest } else { header };
    let (word, rest) = first_word(rest);
    if word != "def" {
        return None;
    }
    let (name, _) = first_word(rest);
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Emits the blocks for ONE construct spanning `[start, end]`.
///
/// A `def` becomes one block, nested functions and all: a nested function only
/// runs when its enclosing function does, so it is part of what that function
/// means and there is nothing to gain by separating them.
///
/// A `class` is different, and getting it wrong was a real under-selection bug.
/// A class BODY runs at class-definition time -- i.e. at import, i.e. during
/// pytest collection -- exactly like module-level code. Treating the whole class
/// as one definition block made class-level code invisible to selection: no test
/// is attributed those lines (they never run inside a test's coverage context),
/// and a definition block is excluded from the preamble by construction, so
/// nobody depended on it at all. A class constant, an `Enum` member or a
/// `dataclass` field default could change and select nothing.
///
/// So a class is split the same way the module is: its own statements (the header,
/// field defaults, `Enum` members, method decorators -- everything that runs at
/// definition time) become NON-definition blocks that land in the preamble, and
/// each method becomes its own definition block that only the tests executing it
/// depend on. Nested classes recurse. That is both correct and finer-grained than
/// treating the class as one unit: editing one method no longer selects every test
/// that touches any part of the class.
fn emit_construct(
    lines: &[&str],
    states: &[LineState],
    start: usize,
    end: usize,
    depth: usize,
    out: &mut Vec<Block>,
) -> Option<()> {
    if depth > MAX_NESTING {
        return None;
    }
    let end = trim_trailing_inert(states, start, end);
    let header = lines[start];

    if !is_class_header(header) {
        push_block(lines, states, start, end, is_definition_header(header), out);
        return Some(());
    }

    // The class body's own indentation level: the shallowest logical line inside
    // it. Everything at exactly that level is a statement of the class body.
    let body_indent = ((start + 1)..=end)
        .filter(|&i| states[i].logical_start)
        .map(|i| states[i].indent)
        .min();
    let Some(body_indent) = body_indent else {
        // `class Foo: pass`, or a class whose body is only a docstring: nothing to
        // split, and all of it runs at definition time.
        push_block(lines, states, start, end, false, out);
        return Some(());
    };
    let members: Vec<usize> = ((start + 1)..=end)
        .filter(|&i| states[i].logical_start && states[i].indent == body_indent)
        .collect();

    // The header, plus anything before the first member.
    push_block(lines, states, start, members[0] - 1, false, out);
    for (n, &member) in members.iter().enumerate() {
        let member_end = members.get(n + 1).map(|next| next - 1).unwrap_or(end);
        emit_construct(lines, states, member, member_end, depth + 1, out)?;
    }
    Some(())
}

/// Splits Python source into blocks. `None` means "this file cannot be
/// confidently split", which callers must treat as having no block data at all.
pub fn analyze(source: &[u8]) -> Option<FileBlocks> {
    let text = std::str::from_utf8(source).ok()?;
    // `\r\n` is normalised away here rather than being hashed, so a file's block
    // hashes do not depend on which platform wrote it. The line CONTENT is
    // otherwise untouched -- no trailing-whitespace stripping, no comment
    // removal -- because inside a string literal every one of those is real
    // content, and "probably inert" is not a standard this module gets to use.
    let lines: Vec<&str> = text.split('\n').map(|l| l.trim_end_matches('\r')).collect();

    let mut states: Vec<LineState> = Vec::with_capacity(lines.len());
    let mut string_state: Option<StringState> = None;
    let mut depth: i32 = 0;
    let mut continued = false;
    for line in &lines {
        states.push(LineState {
            starts_in_string: string_state.is_some(),
            starts_continued: depth > 0 || continued,
            inert: false,
            logical_start: false,
            indent: 0,
        });
        if !scan_line(line, &mut string_state, &mut depth, &mut continued) {
            return None;
        }
    }
    // An unclosed triple-quoted string or bracket at EOF means the file is not
    // valid Python (or the scanner lost track); either way its blocks cannot be
    // trusted.
    if string_state.is_some() || depth != 0 {
        return None;
    }

    for (idx, line) in lines.iter().enumerate() {
        let state = &mut states[idx];
        state.inert = is_inert(line, state);
        state.logical_start = !state.starts_in_string && !state.starts_continued && !state.inert;
        if !state.starts_in_string && !state.inert {
            let leading: String = line.chars().take_while(|c| c.is_whitespace()).collect();
            // Indentation is compared as a character count, which is only a valid
            // ordering while one line's leading whitespace is a prefix-extension of
            // a shallower one's. Python requires that of any file it will run, with
            // one exception this cannot see through: a tab and a run of spaces can
            // denote the same level while counting differently. Rather than guess
            // at a tab width -- and get block boundaries wrong, which is how a test
            // silently stops being selected -- a tab in leading whitespace taints
            // the file, and it falls back to selecting every test covering it.
            if leading.contains('\t') {
                return None;
            }
            state.indent = leading.chars().count();
        }
    }

    let top: Vec<usize> = (0..lines.len())
        .filter(|&i| states[i].logical_start && states[i].indent == 0)
        .collect();
    // An indented logical line before any top-level construct has opened one is
    // not classifiable -- and is not valid Python either.
    if let Some(first) = top.first() {
        if (0..*first).any(|i| states[i].logical_start) {
            return None;
        }
    } else if (0..lines.len()).any(|i| states[i].logical_start) {
        return None;
    }

    let mut blocks: Vec<Block> = Vec::with_capacity(top.len());
    for (n, &start) in top.iter().enumerate() {
        let end = top
            .get(n + 1)
            .map(|next| next - 1)
            .unwrap_or(lines.len() - 1);
        emit_construct(&lines, &states, start, end, 0, &mut blocks)?;
    }

    let headers: Vec<&str> = blocks
        .iter()
        .map(|b| lines[b.start_line as usize - 1])
        .collect();
    let shape_hash = hash_with_tag("shape", &headers);
    let mut preamble: Vec<&str> = vec![&shape_hash];
    for block in &blocks {
        if !block.is_definition {
            preamble.push(&block.hash);
        }
    }
    let preamble_hash = hash_with_tag("preamble", &preamble);

    Some(FileBlocks {
        shape_hash,
        preamble_hash,
        blocks,
    })
}

/// Whether a path is one this module can say anything about at all. Everything
/// else -- a `.txt` fixture, a `.json` config, a compiled asset -- has no block
/// structure, gets no block data, and therefore keeps selecting every test that
/// covers it, exactly as before.
pub fn is_python_path(path: &str) -> bool {
    path.ends_with(".py")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks_of(src: &str) -> FileBlocks {
        analyze(src.as_bytes()).expect("source must be scannable")
    }

    fn hashes(src: &str) -> Vec<String> {
        blocks_of(src)
            .blocks
            .iter()
            .map(|b| b.hash.clone())
            .collect()
    }

    const TWO_FUNCS: &str =
        "import os\n\n\ndef add(a, b):\n    return a + b\n\n\ndef sub(a, b):\n    return a - b\n";

    #[test]
    fn a_file_splits_into_one_block_per_top_level_construct() {
        let fb = blocks_of(TWO_FUNCS);
        assert_eq!(fb.blocks.len(), 3);
        assert_eq!((fb.blocks[0].start_line, fb.blocks[0].end_line), (1, 1));
        assert!(!fb.blocks[0].is_definition, "an import is module-level");
        assert_eq!((fb.blocks[1].start_line, fb.blocks[1].end_line), (4, 5));
        assert!(fb.blocks[1].is_definition);
        // Trailing blank lines are trimmed, so the block ends at its last real line.
        assert_eq!((fb.blocks[2].start_line, fb.blocks[2].end_line), (8, 9));
    }

    /// THE CASE THIS WHOLE FIX EXISTS FOR. Appending a comment changes the file's
    /// bytes and nothing else -- no block's hash and not the shape.
    #[test]
    fn appending_a_trailing_comment_changes_no_block_and_not_the_shape() {
        let before = blocks_of(TWO_FUNCS);
        let after = blocks_of(&format!("{TWO_FUNCS}\n# nitro-bench-touch-7\n"));

        assert_eq!(
            hashes(TWO_FUNCS),
            hashes(&format!("{TWO_FUNCS}\n# nitro-bench-touch-7\n"))
        );
        assert_eq!(before.shape_hash, after.shape_hash);
    }

    /// THE UNSOUNDNESS A LINE-SET COMPARISON HAS AND THIS DOES NOT: inserting a
    /// statement into a function leaves every previously-executed line present,
    /// but must still register as a change to that function.
    #[test]
    fn inserting_a_statement_into_a_function_changes_that_functions_block() {
        let edited = TWO_FUNCS.replace("    return a + b", "    print(\"boom\")\n    return a + b");
        let before = hashes(TWO_FUNCS);
        let after = hashes(&edited);
        assert_ne!(before[1], after[1], "the edited function must change");
        assert_eq!(before[2], after[2], "the untouched function must not");
        assert_eq!(before[0], after[0], "nor the untouched import");
    }

    /// Content identity, not position: moving a function down the file leaves its
    /// hash alone (only the shape changes, because the header order did).
    #[test]
    fn moving_a_block_keeps_its_hash_and_only_changes_the_shape() {
        let reordered = "import os\n\n\ndef sub(a, b):\n    return a - b\n\n\ndef add(a, b):\n    return a + b\n";
        let before = blocks_of(TWO_FUNCS);
        let after = blocks_of(reordered);
        let before_set: HashSet<String> = before.blocks.iter().map(|b| b.hash.clone()).collect();
        let after_set: HashSet<String> = after.blocks.iter().map(|b| b.hash.clone()).collect();
        assert_eq!(before_set, after_set);
        assert_ne!(before.shape_hash, after.shape_hash);
    }

    /// A new top-level definition leaves every existing hash present, so only the
    /// shape can catch it -- and it must, because the new `def add` shadows the
    /// old one for every caller below it.
    #[test]
    fn adding_a_shadowing_definition_changes_the_shape() {
        let shadowed = format!("{TWO_FUNCS}\n\ndef add(a, b):\n    return 0\n");
        let before = blocks_of(TWO_FUNCS);
        let after = blocks_of(&shadowed);
        for hash in &before.blocks {
            assert!(
                after.blocks.iter().any(|b| b.hash == hash.hash),
                "every old block is still present, which is why the shape is needed"
            );
        }
        assert_ne!(before.shape_hash, after.shape_hash);
    }

    /// Two byte-identical module-level statements: `x += 1` twice does something
    /// different from `x += 1` once, but a SET of block hashes cannot tell them
    /// apart. The shape hash walks the headers in order, so it can.
    #[test]
    fn deleting_one_of_two_identical_module_level_statements_changes_the_shape() {
        let twice = "x = 0\nx += 1\nx += 1\n";
        let once = "x = 0\nx += 1\n";
        let before = blocks_of(twice);
        let after = blocks_of(once);
        let after_set = after.available_hashes();
        assert!(
            before.blocks.iter().all(|b| after_set.contains(&b.hash)),
            "the surviving duplicate keeps every block hash present"
        );
        assert_ne!(
            before.shape_hash, after.shape_hash,
            "the ordered shape is what makes the deletion visible"
        );
        assert!(
            !after_set.contains(&before.preamble_hash),
            "and the preamble carries the shape, so the recorded dependency stops being satisfied"
        );
    }

    /// A class body runs at class-definition time -- i.e. at import, i.e. during
    /// pytest collection -- so it is module-level code that happens to be indented,
    /// and it is split the same way the module is: the class's own statements
    /// become NON-definition blocks (which land in the preamble every test depends
    /// on) and each method becomes its own definition block.
    #[test]
    fn a_class_splits_into_its_own_statements_plus_one_block_per_method() {
        let src = "class Foo:\n    X = 1\n\n    def m(self):\n        return self.X\n\n\ndef free():\n    return 2\n";
        let fb = blocks_of(src);
        assert_eq!(fb.blocks.len(), 4);

        assert_eq!((fb.blocks[0].start_line, fb.blocks[0].end_line), (1, 1));
        assert!(
            !fb.blocks[0].is_definition,
            "the class header runs at import"
        );

        assert_eq!((fb.blocks[1].start_line, fb.blocks[1].end_line), (2, 2));
        assert!(
            !fb.blocks[1].is_definition,
            "a class-level assignment runs at import and must reach the preamble"
        );

        assert_eq!((fb.blocks[2].start_line, fb.blocks[2].end_line), (4, 5));
        assert!(fb.blocks[2].is_definition, "the method is a definition");

        assert_eq!((fb.blocks[3].start_line, fb.blocks[3].end_line), (8, 9));
        assert!(fb.blocks[3].is_definition);
    }

    /// THE UNDER-SELECTION BUG THIS SPLIT EXISTS TO FIX. When a class was one
    /// definition block, class-level code was attributed to NOTHING: no test
    /// executes those lines (they run at import), and a definition block is
    /// excluded from the preamble by construction. So a class constant could
    /// change and no test depended on it.
    #[test]
    fn a_class_level_constant_is_part_of_the_preamble() {
        let src = "class Client:\n    MAX_RETRIES = 3\n\n    def fetch(self):\n        return 1\n";
        let base = blocks_of(src);
        let edited = blocks_of(&src.replace("MAX_RETRIES = 3", "MAX_RETRIES = 99"));

        assert_ne!(
            base.preamble_hash, edited.preamble_hash,
            "a class constant must reach the preamble, or nothing depends on it"
        );
        // And the method is untouched, so precision is not lost to get correctness.
        assert_eq!(base.blocks[2].hash, edited.blocks[2].hash);
    }

    /// The precision this split buys back: editing one method leaves the rest of
    /// the class -- and the preamble -- alone, where previously any edit anywhere
    /// in a class changed the one block every test covering it depended on.
    #[test]
    fn editing_one_method_leaves_the_other_methods_and_the_preamble_alone() {
        let src = "class Foo:\n    def a(self):\n        return 1\n\n    def b(self):\n        return 2\n";
        let base = blocks_of(src);
        let edited = blocks_of(&src.replace("        return 1", "        return 11"));

        assert_eq!(base.preamble_hash, edited.preamble_hash);
        assert_ne!(
            base.blocks[1].hash, edited.blocks[1].hash,
            "method a changed"
        );
        assert_eq!(
            base.blocks[2].hash, edited.blocks[2].hash,
            "method b did not"
        );
    }

    /// A method's decorator runs at class-definition time, exactly like a
    /// module-level decorator, so it belongs to the preamble rather than to the
    /// method it decorates.
    #[test]
    fn a_method_decorator_is_class_level_code() {
        let src = "class Foo:\n    @property\n    def x(self):\n        return 1\n";
        let fb = blocks_of(src);
        assert_eq!(fb.blocks.len(), 3);
        assert!(!fb.blocks[1].is_definition, "@property runs at import");
        assert_eq!((fb.blocks[1].start_line, fb.blocks[1].end_line), (2, 2));
        assert!(fb.blocks[2].is_definition);
    }

    #[test]
    fn a_nested_class_is_split_the_same_way() {
        let src = "class Outer:\n    class Inner:\n        Y = 2\n\n        def m(self):\n            return self.Y\n";
        let fb = blocks_of(src);
        let inner_constant = fb
            .blocks
            .iter()
            .find(|b| b.start_line == 3)
            .expect("the nested class's constant must be its own block");
        assert!(
            !inner_constant.is_definition,
            "a nested class's body runs at import too"
        );
        assert!(fb
            .blocks
            .iter()
            .any(|b| b.start_line == 5 && b.is_definition));
    }

    /// A class with nothing to split stays one block -- and a NON-definition one,
    /// since all of it runs at definition time.
    #[test]
    fn a_class_with_no_members_is_one_module_level_block() {
        let fb = blocks_of("class Empty:\n    pass\n");
        assert_eq!(fb.blocks.len(), 2);
        assert!(fb.blocks.iter().all(|b| !b.is_definition));
    }

    /// A function is NOT split: a nested function only runs when its enclosing
    /// function does, so it is part of what that function means.
    #[test]
    fn a_nested_function_stays_inside_its_enclosing_function() {
        let src = "def outer():\n    def inner():\n        return 1\n    return inner()\n";
        let fb = blocks_of(src);
        assert_eq!(fb.blocks.len(), 1);
        assert!(fb.blocks[0].is_definition);
        assert_eq!((fb.blocks[0].start_line, fb.blocks[0].end_line), (1, 4));
    }

    /// Tab-indented source cannot be ordered against space-indented source by
    /// character count without guessing a tab width, and a wrong guess moves block
    /// boundaries -- which is how a test silently stops being selected. Taint.
    #[test]
    fn tab_indentation_taints_the_file() {
        assert!(analyze(b"def f():\n\treturn 1\n").is_none());
    }

    #[test]
    fn a_decorator_is_module_level_so_every_covering_test_depends_on_it() {
        let src = "@register\ndef handler():\n    return 1\n";
        let fb = blocks_of(src);
        assert_eq!(fb.blocks.len(), 2);
        assert!(
            !fb.blocks[0].is_definition,
            "the decorator line runs at import"
        );
        assert!(fb.blocks[1].is_definition);
    }

    #[test]
    fn async_def_is_a_definition_but_a_lookalike_identifier_is_not() {
        assert!(is_definition_header("async def go():"));
        assert!(is_definition_header("def go():"));
        assert!(is_definition_header("class Go:"));
        assert!(!is_definition_header("defaults = 1"));
        assert!(!is_definition_header("classifier = 1"));
        assert!(!is_definition_header("asyncio.run(main())"));
    }

    // --- the scanner's adversarial cases: everything that could split a block in
    // the wrong place, which is the one way this module can cause a test to be
    // silently skipped ---

    /// Arguments at column 0 inside a call are legal Python and are NOT top-level
    /// constructs. Splitting there would put a statement's own arguments in a
    /// different block from the statement, so editing an argument would leave the
    /// block a test recorded untouched.
    #[test]
    fn column_zero_lines_inside_brackets_do_not_start_a_block() {
        let src = "result = call(\narg1,\narg2,\n)\n\n\ndef f():\n    return result\n";
        let fb = blocks_of(src);
        assert_eq!(fb.blocks.len(), 2);
        assert_eq!((fb.blocks[0].start_line, fb.blocks[0].end_line), (1, 4));

        let edited = "result = call(\narg1,\narg9,\n)\n\n\ndef f():\n    return result\n";
        assert_ne!(hashes(src)[0], hashes(edited)[0]);
    }

    /// A triple-quoted string can contain anything, including lines that look
    /// exactly like top-level code or like comments. Neither may split a block or
    /// be trimmed as inert.
    #[test]
    fn column_zero_lines_inside_a_triple_quoted_string_do_not_start_a_block() {
        let src = "QUERY = \"\"\"\ndef not_really():\n# not a comment\n\"\"\"\n\n\ndef f():\n    return QUERY\n";
        let fb = blocks_of(src);
        assert_eq!(fb.blocks.len(), 2);
        assert_eq!((fb.blocks[0].start_line, fb.blocks[0].end_line), (1, 4));

        let edited = src.replace("# not a comment", "# edited text");
        assert_ne!(
            hashes(src)[0],
            hashes(&edited)[0],
            "text inside a string is content, not a comment"
        )
    }

    #[test]
    fn a_backslash_continuation_does_not_start_a_block() {
        let src = "total = 1 + \\\n2 + \\\n3\n\n\ndef f():\n    return total\n";
        let fb = blocks_of(src);
        assert_eq!(fb.blocks.len(), 2);
        assert_eq!((fb.blocks[0].start_line, fb.blocks[0].end_line), (1, 3));
    }

    #[test]
    fn quotes_inside_comments_and_comment_marks_inside_strings_do_not_confuse_the_scanner() {
        let src = "a = 1  # it's fine\nb = \"# not a comment\"\n\n\ndef f():\n    return a, b\n";
        let fb = blocks_of(src);
        assert_eq!(fb.blocks.len(), 3);
    }

    #[test]
    fn escaped_quotes_do_not_end_a_string_early() {
        let src = "a = \"say \\\"hi\\\" now\"\nb = 2\n";
        let fb = blocks_of(src);
        assert_eq!(fb.blocks.len(), 2);
    }

    #[test]
    fn a_raw_string_ending_in_an_escaped_quote_is_scanned_as_one_string() {
        let src = "PATTERN = r\"\\\"\"\nb = 2\n";
        let fb = blocks_of(src);
        assert_eq!(fb.blocks.len(), 2);
    }

    #[test]
    fn crlf_line_endings_produce_the_same_blocks_as_lf() {
        let lf = "a = 1\n\n\ndef f():\n    return a\n";
        let crlf = lf.replace('\n', "\r\n");
        assert_eq!(hashes(lf), hashes(&crlf));
        assert_eq!(blocks_of(lf).shape_hash, blocks_of(&crlf).shape_hash);
    }

    #[test]
    fn an_empty_file_has_no_blocks_and_is_not_a_taint() {
        let fb = blocks_of("");
        assert!(fb.blocks.is_empty());
        // Nothing executable can live here, so there is nothing to depend on --
        // but a covered line claiming otherwise must still taint.
        assert!(fb.dependency_for(&[]).is_some());
        assert!(fb.dependency_for(&[1]).is_none());
    }

    #[test]
    fn a_comment_only_file_has_no_blocks() {
        assert!(blocks_of("# just a note\n\n# and another\n")
            .blocks
            .is_empty());
    }

    // --- taints: everything the scanner refuses to guess about ---

    #[test]
    fn an_unterminated_triple_quoted_string_taints_the_file() {
        assert!(analyze(b"QUERY = \"\"\"\nstill open\n").is_none());
    }

    #[test]
    fn an_unterminated_single_quoted_string_taints_the_file() {
        assert!(analyze(b"a = \"oops\nb = 2\n").is_none());
    }

    #[test]
    fn unbalanced_brackets_taint_the_file() {
        assert!(analyze(b"a = call(\nb = 2\n").is_none());
        assert!(analyze(b"a = 1)\n").is_none());
    }

    #[test]
    fn invalid_utf8_taints_the_file() {
        assert!(analyze(&[0xff, 0xfe, 0x00]).is_none());
    }

    #[test]
    fn a_leading_indented_line_taints_the_file() {
        assert!(analyze(b"    x = 1\n").is_none());
    }

    /// PEP 701 (CPython 3.12+) allows an f-string to nest the quote character it
    /// is delimited by. This scanner does not model f-string replacement fields,
    /// so it reads `f"{d["key"]}"` as string / code / string -- the wrong
    /// tokenization. Verified here rather than assumed: it still lands somewhere
    /// safe in every shape found.
    ///
    /// Balanced case: the mis-read closes every string it opens and leaves
    /// bracket depth at zero, so the only consequence is a wrong opinion about a
    /// region of ONE line, which is entirely inside the block that line belongs
    /// to anyway. No block boundary moves, so nothing can be mis-attributed.
    #[test]
    fn a_balanced_pep701_f_string_is_mis_tokenized_without_moving_any_block_boundary() {
        let fb = blocks_of("msg = f\"{d[\"key\"]}\"\n\n\ndef f():\n    return msg\n");
        assert_eq!(fb.blocks.len(), 2);
        assert_eq!((fb.blocks[0].start_line, fb.blocks[0].end_line), (1, 1));
    }

    /// Unbalanced case: the mis-read exposes a bracket or quote that real Python
    /// has inside a string, and every way that can go ends in a taint -- which
    /// selects every test covering the file. This is the direction that matters:
    /// the scanner is never left confidently wrong about where a block ends.
    #[test]
    fn an_unbalanced_pep701_f_string_taints_rather_than_mis_splitting() {
        // The nested `]` reads as a stray closing bracket at depth 0.
        assert!(analyze(b"msg = f\"{d[\"]\"]}\"\n").is_none());
        // An odd number of quotes leaves a single-quoted string open at EOL.
        assert!(analyze(b"msg = f\"{d[\"key]}\"\n").is_none());
    }

    // --- dependency_for ---

    #[test]
    fn a_dependency_is_the_preamble_plus_only_the_definitions_the_test_executed() {
        let fb = blocks_of(TWO_FUNCS);
        // A test that only ever executed `add`.
        let deps = fb.dependency_for(&[4, 5]).unwrap();
        assert!(
            deps.contains(&fb.preamble_hash),
            "the shape and every module-level block, folded into one value"
        );
        assert!(
            deps.contains(&fb.blocks[1].hash),
            "the function it executed"
        );
        assert!(
            !deps.contains(&fb.blocks[2].hash),
            "a function this test never executed is not a dependency"
        );
        assert!(
            !deps.contains(&fb.blocks[0].hash),
            "the module-level import is inside the preamble, not listed a second time"
        );
        assert_eq!(deps.len(), 2, "two entries, not one per module-level block");
    }

    /// The preamble really does stand for its parts: change any one of them and it
    /// changes. Proven for a module-level statement's BODY -- which the shape hash
    /// alone cannot see, since the header line is unchanged -- as well as for the
    /// shape, and proven NOT to move for a change confined to a function body.
    #[test]
    fn the_preamble_changes_when_any_module_level_block_or_the_shape_changes() {
        let src = "CONFIG = {\n    \"k\": 1,\n}\n\n\ndef alpha():\n    return CONFIG\n";
        let base = blocks_of(src);

        let body_edited = blocks_of(&src.replace("\"k\": 1", "\"k\": 2"));
        assert_ne!(
            base.preamble_hash, body_edited.preamble_hash,
            "a module-level statement's body is part of the preamble"
        );
        assert_eq!(
            base.shape_hash, body_edited.shape_hash,
            "and the shape hash alone would NOT have caught it -- the header is unchanged"
        );

        let reordered =
            blocks_of("def alpha():\n    return CONFIG\n\n\nCONFIG = {\n    \"k\": 1,\n}\n");
        assert_ne!(base.preamble_hash, reordered.preamble_hash);

        let fn_edited = blocks_of(&src.replace("    return CONFIG", "    return dict(CONFIG)"));
        assert_eq!(
            base.preamble_hash, fn_edited.preamble_hash,
            "a change confined to a function body must not disturb the preamble"
        );
    }

    #[test]
    fn a_dependency_is_satisfied_by_the_same_file_and_by_a_trailing_comment_edit() {
        let fb = blocks_of(TWO_FUNCS);
        let deps = fb.dependency_for(&[4, 5]).unwrap();
        let touched = blocks_of(&format!("{TWO_FUNCS}\n# nitro-bench-touch-7\n"));
        let available = touched.available_hashes();
        assert!(deps.iter().all(|d| available.contains(d)));
    }

    #[test]
    fn a_covered_line_outside_every_block_taints_the_record() {
        let fb = blocks_of(TWO_FUNCS);
        assert!(fb.dependency_for(&[999]).is_none());
    }

    #[test]
    fn a_definition_block_carries_its_def_name_and_nothing_else_does() {
        let fb = blocks_of("import os\n\n\ndef add(a, b):\n    return a + b\n\n\nasync def fetch(url):\n    return url\n");
        assert_eq!(fb.blocks[0].name, None, "an import block has no name");
        assert_eq!(fb.blocks[1].name.as_deref(), Some("add"));
        assert_eq!(fb.blocks[2].name.as_deref(), Some("fetch"));
    }

    /// The attribution question end to end at the block level: a test recorded
    /// its dependencies against the OLD content, one function's body was then
    /// edited, and `changed_definitions` must name exactly that function --
    /// from the lines the test executed in the NEW content -- while an
    /// untouched function names nothing.
    #[test]
    fn changed_definitions_names_the_edited_function_and_only_it() {
        let old = blocks_of(TWO_FUNCS);
        // A test that ran through BOTH functions, recorded against old content --
        // attribution always compares a test's fresh coverage against that same
        // test's own record.
        let recorded = old.dependency_for(&[4, 5, 8, 9]).unwrap();

        let edited = TWO_FUNCS.replace("return a + b", "return a + b + 1");
        let new = blocks_of(&edited);
        assert_eq!(
            new.changed_definitions(&[4, 5, 8, 9], &recorded),
            vec!["add".to_string()],
            "the edited function must be named; the untouched one it also ran must not"
        );
        assert!(
            !new.preamble_changed(&recorded),
            "a body-only edit leaves module-level code out of it"
        );
    }

    #[test]
    fn a_module_level_edit_reads_as_a_preamble_change_not_a_named_function() {
        let old = blocks_of(TWO_FUNCS);
        let recorded = old.dependency_for(&[4, 5]).unwrap();
        let edited = TWO_FUNCS.replace("import os", "import os, sys");
        let new = blocks_of(&edited);
        assert!(
            new.changed_definitions(&[4, 5], &recorded).is_empty(),
            "no function changed"
        );
        assert!(new.preamble_changed(&recorded));
    }
}
