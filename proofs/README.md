# Search and index invariants

Run `make test-proofs` with Lean 4.22.0 or [elan](https://github.com/leanprover/elan).
The models use only the Lean standard library. Run `make test-rust` for the
corresponding implementation tests.

| Model | Rust code under `crates/fff-core/src` | What is checked |
| --- | --- | --- |
| [Bigrams](Bigrams.lean) | `index/bigram_filter.rs` · `marked_pairs`, `pair_slot`, `query` | The bitmap and byte table agree on bit positions. Packing preserves every printable pair and rejects nonprintable bytes. A substring match survives filtering by adjacent and skipped pairs, including the final partial word. |
| [Sparse](Sparse.lean) | `index/bigram_filter.rs` · `compress_in_pool`, `encode_sparse_column`, `and_sparse_column` | The 32-bit offset limit is exact and stored offsets recover the column bytes. Unsigned LEB128 gaps recover every sorted position. Intersecting with a candidate bitmap keeps exactly the common bits, including across skipped words. |
| [Probes](Probes.lean) | `index/bigram_query.rs` · `fuzzy_bitset` | The probe spacing and miss masks agree with enumerating combinations of the selected positions, including repeated keys. Untracked columns count as present. Starting with the last column and splitting words into chunks preserves the counts. One required hit reduces to a union. |
| [Fuzzy](Fuzzy.lean) | `grep/fuzzy_grep.rs` · `byte_pairs`, `byte_filter` | Keeping one byte pair per key cannot increase the number of misses. Stopping when enough pairs match or too few remain gives the same decision as counting all misses. |
| [Fuzzy](Fuzzy.lean) | `grep/fuzzy_grep.rs` · `required_byte`, `file_lines` | An ASCII byte repeated more often than the typo budget must occur in either case. Given the first such occurrence in a suffix, the cursor test includes both ends of the line and skips a suffix only when it has no occurrence. |
| [Edges](Edges.lean) | `index/bigram_query.rs` · `edges` | Given sound byte sets for each part, concatenation and alternation preserve every possible edge byte, including when optional parts are empty or the set overflows. |
| [Blocks](Blocks.lean) | `grep/large_file/lines.rs` · `record_blocks`, `possible` and `types/file_io.rs` · `is_binary` | A real ASCII case-insensitive substring passes at one of the two alignments. The offset and size checks ensure an accepted summary matches one continuous scan, including an odd final byte. |
| [Windows](Windows.lean) | `grep/large_file.rs` · `Windows`, `scan`, `single_long_line` and `CachedLines::SingleLine` | The padded buffer fits every alignment. Rounded overlap covers every literal hit. The newline checks justify the single-line shortcut. Searching each fragment separately preserves real hits and the clipped display prefix. |
| [Counts](Counts.lean) | `grep/large_file.rs` · `count_lines` | Counting 128 columns in groups of at most 255 rows keeps each byte counter in range. The sum across groups and the tail equals the newline count and fits in a `u64` for any input shorter than 2⁶⁴ bytes. |
| [Lanes](Lanes.lean) | `simd_string_utils/memmem.rs` · `find_in_blocks` | ASCII folding agrees across SIMD lanes and the scalar tail. Full blocks cover all starts before the tail. Joining masks preserves each bit. Verification terminates and returns the earliest exact match in a mask. |
| [Candidates](Candidates.lean) | `grep/large_file/lines.rs` · `CachedLines::search`, `Lines::run` | A narrower literal preserves the cached word, its order before a second word and remembered ASCII case-insensitive misses. The first miss recorded for a file version survives later writes and can only come from that version. A partial scan with enough accepted hits preserves a capped result. The trailing context check leaves enough rows. |
| [Budget](Budget.lean) | `types.rs` · `ContentCacheBudget` | Interleaved reservations, cancellations and releases stay within both caps. Subtractions have enough credit and both counters return to zero after all refunds. |
| [Handles](Handles.lean) | `types/cache.rs` · `Handle::get`, `insert`, `discard` | Rechecking a pinned key identifies the correct file even after generation wrap. An entry that was discarded while pinned cannot be discarded again through the same pin. |
| [Runs](Runs.lean) | `grep/prefilter.rs` · `rank_runs` and `grep/grep.rs` · `perform_grep` | Sorting equal-rank runs stably and concatenating them gives exactly the full stable file order. The bounded probe never accepts a truncated list of runs. Restoring rank after parallel work gives the exact completed prefix on cancellation. |
| [Pages](Pages.lean) | `grep/grep.rs` · `perform_grep` and `grep/types.rs` · `append_batch` | Once a forward worker has seen enough hits, skipping later files cannot change the page. The first cancellation and any number of page stops preserve the complete last file and the next cursor. |
| [Ranking](Ranking.lean) | `score.rs` · `best_in_chunk` and `ranked_page` | Discarding worse candidates, keeping the best K in each worker and merging the results preserves the requested page. Clamping handles offsets and limits up to the machine maximum. |
| [Highlights](Highlights.lean) | `score.rs` · `PathMatcher::highlights`, `grep/fuzzy_grep.rs` and `match_offsets.rs` | Sorted byte positions highlight exactly the characters with at least one matched byte. Merging adjacent and overlapping ranges preserves coverage. |
| [Paths](Paths.lean) | `path_utils.rs` · `fits_path_buffer`, `simd_path.rs` · path storage and suffix comparison | Decoded paths fit their 16-bit fields and leave room for a terminator. Complete parent chunks can be shared. Range extraction and reverse traversal skip padding. |
| [Paths](Paths.lean) | `file_picker.rs` · `tombstone_dirs` and `remove_dir_prefixes` | For filenames without `/`, a prefix ending in `/` matches the full path exactly when it matches the parent. In byte-sorted parents, matches start at or above the prefix and never resume after a gap above that bound. |
| [Paths](Paths.lean) | `file_picker.rs` · `live_dirs_count` | Overlapping prefixes and repeated removals count each live directory once across base and overlay. If every live file has a live parent and no directory changes, the file pass can be skipped. |
| [Snapshot](Snapshot.lean) | `index/snapshot.rs` · `decode`, `check_duplicate_paths` | Given two strictly sorted partitions, the merge scan accepts exactly the lists with unique paths. A strictly ordered boundary permits skipping the scan. |

These are proofs of models. The probe proof assumes the offset product fits.
It checks the miss budget. Whether a given fuzzy match stays within that
budget depends on the matcher and pattern.
The fuzzy byte proof models each character as its original bytes and one
alternative spelling. It assumes matched characters use one of these
spellings and skipped query bytes fit the typo budget. The line length
check assumes the matched bytes form a subsequence of the line. With at
most one highlight per query byte, the density test implies the old span bound.
The products fit in 16 bits for a 512-byte display. The
edge proof uses normalized bytes in traversal order and assumes a part
that can match an empty string is marked nullable.
The bigram proof assumes that the index records
each tracked pair for a fully indexed file. The sparse proof uses natural
numbers and assumes that the encoded positions fit in a machine word.
The block proof assumes a nonempty table, a
stable byte sequence, and no input consumed on interruption. The
window proof considers successful reads, omitting retries that consume no
input. The lane model assumes the CPU masks encode the lane comparisons and
that `trailing_zeros` selects the lowest set bit. The candidate proof
assumes a line-local matcher with mandatory literals and faithful row
positions. The budget model covers one interval between resets and assumes
each release returns a live reservation to its own budget exactly once.
The handle model tracks one raw key and one reader. It assumes the slab
prevents reuse while pinned and the reader observes publication and removal
in the modeled order. The first key load may be arbitrarily stale.
The ranking proof assumes a fixed total order including tie breakers and
the partition guarantee of `select_nth_unstable_by`.
The runs proof assumes `chunk_by` splits equal keys without dropping or
reordering files and `sort_by` satisfies its stable sort contract.
The scheduling proof assumes a permutation of the jobs, a faithful result
for every file before the first skipped index and a sort by file index.
Later jobs may return arbitrary results. The page limit then applies to
the same ordered prefix as in a sequential search.
The highlight proof assumes accurate character boundaries and a sorted
list containing the union of the match positions. It checks byte coverage,
including the case where a position is beyond the end of the path.
The snapshot model represents each distinct directory index and path
pair by its rank in the Rust comparison order. I/O, decoding, regex
extraction, hardware memory ordering, heap overhead, cache invalidation
and FFI are outside these proofs.

The Rust test `rolling_blocks_match_lean_vector_across_reads` uses the same
odd-length input and expected bit table as the Lean example. The adjacent
scanner tests check boundary matches, retry limits, line numbers and byte
offsets against the Rust implementation.
The Rust test `checked_snapshot_accepts_exactly_disjoint_partitions`
checks all pairs of subsets of four files in three directories.
The Rust test `every_byte_pair_matches_ascii_folding_in_blocks_and_tail`
compares all byte pairs with the standard library at three offsets.
The compression tests cover the density thresholds and oversized percentages.
The bigram model checks that the cross products fit in 128 bits and that
the thresholds agree with the whole percentage of populated files.
The lane model's `clear_first` theorem also covers `clear_lowest_set_bit`
in the indexer and search prefilter. The bigram tests exercise all 65,536
byte pairs and 256 marker patterns. They use the Lean example
with gaps of 128 and 16,384 to check the encoded bytes and their intersection
with another bitset.
