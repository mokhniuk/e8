# E8

Solid, deduplicating, content-aware archiver in Rust. Packs files, folders, symlinks,
permissions and mtimes; verifies every file with BLAKE3 on extract. Command: `e8`. Own format: `.e8`
(recognised by its first bytes, not by the file name).

## Install

macOS (Apple Silicon or Intel) and Linux (x86_64 or arm64):

```bash
brew install mokhniuk/tap/e8
```

or

```bash
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/mokhniuk/e8/releases/latest/download/e8-installer.sh | sh
```

Or download an archive from [Releases](https://github.com/mokhniuk/e8/releases). To build from source:

```bash
cargo build --release   # binary: target/release/e8
```

## Use

```bash
e8 c backup.e8 ~/Documents ~/Projects     # create (default mode)
e8 c backup.e8 dir -m fast                # fastest
e8 c backup.e8 dir -m max                 # smaller, slower
e8 c backup.e8 dir -m ultra               # smallest; slow to unpack, needs GBs of memory
e8 l backup.e8                            # list
e8 t backup.e8                            # verify checksums, write nothing
e8 x backup.e8 -C /restore/here           # extract
e8 x backup.e8 --only docs --only a.txt   # extract only these (files or folders, as `e8 l` shows them)
e8 x backup.e8 --existing keep-both       # files already there: replace (default), keep-both, skip
e8 c secret.e8 dir -m max -p              # encrypt (asks for password twice)
E8_PASSWORD=... e8 x secret.e8          # non-interactive (scripts)
e8 c backup.e8 dir -r 5                   # add 5% repair data
e8 protect old.e8 -r 10                   # add/replace repair data on an existing archive
e8 repair --check backup.e8               # find damage, change nothing
e8 repair backup.e8                       # rebuild damaged parts
```

Options: `-j N` threads, `-b MiB` block size (bigger = better ratio, less parallelism, more memory to unpack), `-v` progress.

Creating is safe to repeat: the archive is written to `<name>.partial` and renamed into place only when it
is complete, so a failed run leaves the previous archive untouched. The `.partial` file is removed when the
run fails or is stopped with Ctrl-C or `kill` (not `kill -9`). Two inputs that would get the same path
inside the archive (`a/config.json b/config.json`) are an error rather than one silently replacing the other.

Extracting leaves no half-written files either, in any format: a file that is not yet complete when the
run fails or is stopped with Ctrl-C or `kill` is removed, so every file that is there is whole.

For apps, `--json` reports progress, the entries of a listing, the result and a code for every kind of
error as JSON lines, never asks for anything, and takes a password with `--password-stdin`: see
[docs/app-protocol.md](docs/app-protocol.md). Extracting only some files decodes only the blocks that hold
them.

## Other formats

E8 also reads and writes the common formats. Reading detects the format from the file's content; creating
picks it from the output name.

| format | read (x / l / t) | write (c) | password |
|---|---|---|---|
| `.e8` | yes | yes | AES-256-GCM, hides names |
| `.zip` | yes | yes | AES-256 (WinZip); file names stay visible |
| `.tar`, `.tar.gz`/`.tgz`, `.tar.xz`, `.tar.zst`, `.tar.bz2` | yes | yes | no (tar has none) |
| `.gz` / `.xz` / `.zst` / `.bz2` (single file) | yes | no | - |
| `.7z` | yes | yes | AES-256, hides names |
| `.rar` | no: the only RAR decoder (UnRAR) is not open source | no | - |

```bash
e8 c photos.zip ~/Photos          # zip, readable everywhere
e8 c src.tar.zst project -m max   # tar + zstd
e8 c secret.7z docs -p            # encrypted 7z
e8 x download.7z -C out           # asks for a password only if needed
```

All formats go through the same extraction safety rules (see Security), plus: tar hard links are copied, never
linked, and must point at a file already extracted.

Measured on Rust crate sources (116 MiB, 8,375 files), compared with the usual tool for each format:

| format | tool | bytes | time |
|---|---|---|---|
| zip | `zip -9` (Info-ZIP) | 27,198,773 | 3.9 s |
| zip | **E8** (parallel, already-compressed files stored) | **26,776,491** | **0.6 s** |
| tar.xz | `tar \| xz -9e -T0` | 11,759,636 | 33.3 s |
| tar.xz | **E8 -m max** | **11,262,412** | 39.5 s |
| 7z | `7zz` (default) | 11,907,363 | 10.5 s |
| 7z | **E8** (default) | **11,846,290** | **9.4 s** |
| 7z | `7zz -mx9` | 11,335,169 | 14.6 s |
| 7z | **E8 -m max** | **11,289,578** | **13.0 s** |
| 7z | **E8 -m ultra** | **10,959,497** | **10.7 s** (unpacks in 4.6 s instead of 0.9 s) |
| **.e8** | **E8** (default) | **11,480,187** | **8.5 s** |
| **.e8** | **E8 -m max** | **11,170,005** | **11.4 s** |
| **.e8** | **E8 -m ultra** | **10,418,518** | **9.0 s** (unpacks in 4.3 s instead of 0.6 s) |

Our 7z files are smaller than 7-Zip's own on all four benchmark folders (0.1-0.6%; 3-18% on text in `ultra`,
see [bench/results.md](bench/results.md)), take 6-38% less time and 2-21% less memory to make, and open in any
7-Zip as fast as its own. E8 writes the 7z container itself (`src/sevenz.rs`): 7-Zip's LZMA2 encoder with our
settings (5-byte hashing, longer matches, text sorted by type), x86/ARM64/Delta filters, sound and pictures as differences in small blocks of their own (prediction needs the `.e8` format), already-compressed
files packed lightly unless they share content or shrink (then with a big dictionary); in `ultra`, PPMd for text and near-duplicate files grouped apart from unique ones. Big folders
are cut into pieces the way 7-Zip cuts them, packed side by side within a memory budget, and 7-Zip unpacks
those pieces on several threads.
Zip cannot go much smaller because of its compression method
(Deflate); zopfli was measured at 5% smaller for 40-100x the time and left out.

## Why smaller than zip / tar.gz

The codecs are standard (zstd, LZMA2). The gain comes from what happens around them:

1. **Solid blocks** — files concatenated before compression, so redundancy *between* files is found (zip compresses each file alone).
2. **Whole-file dedup** — identical files stored once (only same-size files are hashed, so it's cheap).
3. **Classification + grouping** — text, ARM64/x86 executables, plain sound and pictures (WAV, AIFF, CAF, AU, BMP, uncompressed TIFF, PNM: read from the file's header, then checked on a sample), already-compressed media are separated; inside a group files are sorted by extension, then path (text) or file name (programs, binary data), so similar files (and versions of the same project) land next to each other in the window. Already-compressed files (mp4, zip, HEIC, arithmetic-coded jpg... by name or by the first bytes) are tested first: those that share content with each other or shrink under a quick compressor form a group with a big dictionary, the rest a group with light settings.
4. **Filters** — address conversion for x86 (E8/E9) and ARM64 (BL, ADRP) code, including macOS universal binaries; a delta filter for sound and pictures whose layout is not known in full (floating-point sound, 16-bit pixels) and for `fast` and `.7z` output: each byte is replaced by its difference from the same byte of the previous sample frame or pixel.
   **Prediction for sound and pictures** — where the header gives the full layout (WAV, AIFF/AIFC, CAF, AU with whole-number samples of 1 to 4 bytes; BMP, TIFF, PPM/PGM with one byte a sample), each sample is predicted from the ones before it and only the error is stored, with an adaptive arithmetic coder (`src/pcm.rs`, `src/pix.rs`, `src/rc.rs`). Sound: two adaptive filters in a row, one of which also looks at the other channel; zero low bits (16-bit sound kept in 24 or 32) are left out. Pictures: several simple guesses from the pixels to the left and above and from the colours already known in the pixel, blended with weights that keep adapting, the error coded in a context set by how busy the neighbourhood is. A sample of each file is tried first; a block that gains nothing falls back to the filter. System ringtones as WAV or AIFF come out 58% smaller than from 7-Zip (39.6 MB against 94.2 MB; FLAC: 42.7 MB) in 1.0 s instead of 5.9 s; wallpapers as BMP or TIFF 31% smaller (45.5 MB against 65.6 MB; PNG: 57.4 MB) in 0.9-1.1 s instead of 13-18 s.
   **JPEG repacking** — baseline and progressive JPEG files are decoded to their coefficients, which an adaptive arithmetic coder packs again (`src/jpeg/`); unpacking writes the original Huffman code back, byte for byte, and only files that survive that round trip in memory are repacked. Context comes from the neighbouring blocks, and the first row, column and DC of a block are guessed from the edge of the neighbour (the value that carries the picture on smoothly across the border). Big pictures are cut into lanes of about 1 MiB that pack and unpack on all cores. 1177 system JPEGs come out 16.8% smaller than from 7-Zip (116.3 MB against 139.7 MB) in 1.6 s instead of 4.5 s, unpacked as fast and in a third of the memory. Progressive pictures are read scan by scan a row of blocks at a time and their scans written again row by row when unpacking, so no picture is held whole: 12.5-19% smaller than from 7-Zip, packed in half the time and a third of the memory.
   **Deflate recompression** — PDF documents, zip/jar archives, gzip files and PNG pictures (by their first bytes, then checked on the file's first 256 KiB) are searched for Deflate streams (zlib streams anywhere, zip entries, gzip members, PNG IDAT chunks). Each stream is inflated, and the zlib settings (level, strategy, memory level, window) that write it again bit for bit are searched for with a port of zlib's deflate (`src/deflate/`), cut short as soon as a symbol differs; streams no zlib wrote stay as they are. A block becomes the list of streams and their settings plus its bytes with every stream's data in its place; that goes through a long-range pass that looks windows up only at content-defined marks (four times quicker than the one for text), then LZMA2's fast parser in parts of 1 MiB side by side. Unpacking writes the streams again on every core, long ones in parts from restart points recorded when packing (a block that ends in a match leaves zlib in a known state), over the expanded block itself, one block at a time. Streams that would take longer to write again than 7-Zip takes to unpack them are left alone, and PNG pictures are recompressed only in `ultra`. PDF documents come out 12-26% smaller than from 7-Zip, Java archives 20-23%, packed in 27-80% of the time; see [bench/results.md](bench/results.md).
   **MP3 repacking** — MP3 files (MPEG-1, 2 and 2.5 layer III, by their first bytes, after any ID3 tag) are read frame by frame to their scale factors and quantized frequency values (`src/mp3/`). Each frame is written again in memory, and only frames that come back bit for bit are repacked; the rest, tags and cover pictures stay as they are, in a side stream packed with LZMA. The values are coded with an adaptive arithmetic coder in place of MP3's fixed Huffman tables, each in the context of the values before it, the same frequency in the granule before and in the other channel; side information is coded from the granule before. The bit reservoir makes a run of frames one stream of data, which is cut into lanes of about 512 KiB at frames whose data starts on its own; lanes pack and unpack on all cores. Unpacking writes the Huffman codes, the side information, the CRC and every frame back in place. LAME-encoded music comes out 11.4% smaller than from 7-Zip, packed in a third of the time and memory and unpacked faster in under half the memory (13.1 MB against 14.7 MB, 0.14 s against 0.42 s); system sounds 12.0% smaller, in 40% of the time and memory, unpacked faster in less memory.
5. **Little CPU on files that are compressed already** — mp4/zip/progressive jpg etc. get a 4 MiB dictionary in 4 MiB blocks, one per core: enough for what is left in them (tags, a colour profile shared by every picture, what the format's own coder left: 0.1-1.2%), smaller than 7-Zip's result in half its time on folders of photos and music, at a third of the memory. `fast` stores them as they are.
6. **Codec per block** — text goes through a long-range pass first (repeats of 192+ bytes anywhere in the block become "copy from there" notes), then 7-Zip's LZMA2 encoder packs what is left; other data goes to the same encoder directly, tuned per data type (ARM64 code gets `lc=2 lp=2 pb=2`). The encoder hashes 5 bytes instead of 7-Zip's 4, which is 15-20% faster; part of that time is spent on longer matches, which makes the output smaller than 7-Zip's at the same dictionary size. `ultra` mode swaps LZMA2 for PPMd on text.
7. **Parallel blocks within a memory budget** — blocks compress on several cores, as many as fit the mode's budget (0.9 GiB in `default`, 2.2 GiB in `max`); the block at the head of the queue writes straight into the archive, the others buffer only their packed bytes. Unpacking decodes straight from the archive file into the output buffer; blocks start in order as soon as a core and room in a 320 MiB budget are free, and are written in order as they finish.
8. **Memory that is really given back** — buffers of 1 MiB and more are mapped from the system directly and unmapped when freed (`src/mem.rs`); the macOS allocator otherwise keeps every freed buffer, which had dead blocks counted against the process.

## Modes

| mode      | codec                              | for                                        |
|-----------|------------------------------------|--------------------------------------------|
| `fast`    | zstd 3 + long matching             | quick backups, still ~35% smaller than zip |
| `default` | text: long-range pass + LZMA2 (16 MiB dictionary); other: LZMA2 (32 MiB dictionary); 7-Zip "normal" effort | beats 7-Zip's default on size, pack time, unpack time, pack memory and unpack memory on all four benchmark folders |
| `max`     | the same with 7-Zip "ultra" effort and a dictionary up to 192 MiB | beats 7-Zip `-mx9` on the same five counts |
| `ultra`   | text: best of PPMd / long-range + PPMd (in parallel); other: LZMA2 at its strongest | smallest output (7-18% below `max` on text); text unpacks 6-18x slower and needs up to ~1.2 GB to unpack, ~2 GB to pack |

## Format

```
[header E8 "E8" 00, v1] [compressed blocks...] [zstd-compressed index] [footer: index offset, length, E8 "E8END01"]
```
Simple explanation of all of this: [docs/how-it-works.md](docs/how-it-works.md).

Index lists groups (filter), blocks (codec, offset, raw range) and entries (path, mode, mtime, kind, stream range, BLAKE3).

## Security

**Encryption** (`-p`): key from the password with Argon2id (256 MiB, 3 passes — every password guess costs
an attacker that much), random 16-byte salt per archive. Every compressed block and the index are sealed with
AES-256-GCM; file names, sizes and contents are hidden. The header is authenticated by every sealed piece and
each nonce encodes the piece's position, so any edit, swap, truncation or wrong password is detected before
any file is written. Passwords are read from a no-echo prompt or `E8_PASSWORD`, never from command-line
arguments (visible to other users), and key material is zeroized after use.

Without `-p`, BLAKE3 checksums detect accidental corruption but not deliberate edits (anyone can recompute
them).

**Extraction** rejects absolute paths, `..`, empty components and NUL bytes; refuses to write through any
symlink inside the destination; creates symlinks only after all files; strips setuid/setgid bits;
validates every offset in the index before use. A file whose content fails its checksum, or whose data
ends early, is removed again rather than left looking whole. Names are shown in listings and messages with
control characters and text-reordering characters written out (`\u{1b}`), so a crafted name cannot send
escape sequences to the terminal or fake a line of output.

**Hostile archives**: decoder memory is capped (1 GiB per block, zstd window 256 MiB, Argon2 parameters
bounded), block size capped at 1 GiB. A block may not ask for more decoder memory than its own size
justifies (PPMd model at most 12x the block; LZMA2 decodes inside the block's own output buffer, whatever
dictionary it declares), so the 320 MiB budget for blocks decoded in parallel (or one block, if bigger) holds
for crafted archives too. The list of files is the one part whose memory follows what an archive
says rather than its size (800 bytes of index can list four million entries, and one name can repeat 4 KiB
of the name before it for three bytes): it is decoded within a quarter of the machine's memory (at least
512 MiB), every count is checked against that before anything is allocated for it, and an index that needs
more is refused. `tests/fuzz.rs` throws thousands of corrupted archives (random byte
damage, structurally valid but wrong indexes, garbage into every decoder) at the reader in debug mode:
no panics, no writes outside the destination. It found and fixed one integer underflow in the long-range
decoder that, in release builds, allowed unbounded memory growth.

**Repair records** (`-r PERCENT`, `e8 protect`): Reed-Solomon parity appended after the archive, like
RAR's recovery record. The archive is cut into up to 4096 shards (at least 4 KiB each), each with a BLAKE3
fingerprint, so damaged shards are located exactly; with `-r 5` any damaged shards adding up to ~5% of the
archive can be rebuilt, whether scattered or one contiguous hole. The fingerprint table is stored twice and
can be found by scanning if the end of the file is lost. `e8 repair` builds the fixed file next to the
original, checks every shard against its fingerprint, and only then replaces the original. `e8 protect`
on an archive that already has repair data checks it first and refuses to replace the data of a damaged
archive (repair first). `protect` stopped half way cuts the file back to the archive alone; after a hard
kill the archive still opens (its end is found by its own footer) and can be protected again. Covers bit rot,
bad sectors, a broken download chunk and a cut-off end; not inserted/deleted bytes. Works on encrypted
archives (it protects the encrypted bytes). Measured on a 117 MiB archive: protect 0.05 s, repairing a
5 MiB hole 0.13 s.

Not yet: external security audit, coverage-guided fuzzing (cargo-fuzz needs nightly Rust).

## Tests & benchmark

```bash
cargo test --release
cargo test --test fuzz                 # debug build; E8_FUZZ_ITERS=3000 for a longer run
bench/bench.sh "label" /some/dir     # compares vs zip, gzip, zstd, xz (and 7z if installed)
```
Results: [bench/results.md](bench/results.md). Short version: against 7-Zip, `default` (vs 7-Zip's default) and `max` (vs `-mx9`) are ahead on all four test folders in size (0.1-11% smaller), pack time (5-40% less), unpack time (20-45% less; equal on pure ARM64 binaries), pack memory (5-64% less) and unpack memory (1-37% less). `ultra` is the smallest of all (7-18% below `max` on text) and pays for it when unpacking. zip and gzip use far less memory (a few MiB), xz unpacks in less memory, and zstd unpacks programs faster; `fast` is 11-68% smaller than zip/gzip and 5-40x quicker.

## Third-party code

`vendor/lzma-sdk/`: LZMA SDK 25.01 by Igor Pavlov, public domain. Licences of all bundled libraries: `THIRD-PARTY-LICENSES.html` in every download (made with `cargo about generate about.hbs -o THIRD-PARTY-LICENSES.html`). `build.rs` compiles `MtCoder.c`, `MtDec.c`, `7zStream.c`,
which the `lzma-sdk-sys` crate leaves out.

## Limits / next steps

- Unix only (macOS/Linux): uses Unix paths, modes, symlinks.
- Extended attributes, ACLs, hard links, sparse files are not preserved.
- Binaries/apps lead over 7-Zip is thin (0.1-0.4%): it is the same engine with better settings. More would need executable-aware splitting (code, strings and tables in separate streams) or a context-mixing model.
- Unpacking needs a whole block in memory (65-250 MiB on the test folders); xz needs 65 MiB, zip and gzip a few. A sliding window would fix that for everything but long-range-coded text.
- `ultra` unpacks text at PPMd speed (25-40 MB/s) with the model's memory (up to 1.2 GB).
- Already-compressed files (zip, mp4, HEIC...) cost time for very little: `default` packs them at about 60 MB/s on 10 cores to gain 0.1-1.2%, because 7-Zip does and would otherwise end smaller. On 545 MB of system wallpapers that is 9.8 s for 0.3% (7-Zip: 9.1 s, 5 KB smaller, three times the memory); `fast` stores the same folder in 0.3 s.
- JPEG: progressive files unpack slower than from 7-Zip (0.13 against 0.05 s on 16 MB), which hardly compresses them (98% of their size) and so unpacks them at the speed of a copy; unpacking a small folder of JPEGs needs 21 MiB against 7-Zip's 16 (45 against 35 MiB for progressive ones); `.7z` output cannot hold the coefficient coder (`max -> .7z` 0.6% bigger than 7-Zip -mx9 on the system JPEGs).
- MP3: layer I and II files and free-format bitrates stay as they are (compressed like other packed files), and so do frames that do not come back bit for bit; `fast` stores MP3 files and `.7z` output cannot hold the coder (as `.7z` in `max` they take 0.6-0.8 s to pack against 7-Zip -mx9's 0.2-0.4 s, a little smaller).
- Video files that share a stream or carry padding go through 7-Zip's own settings and come out level with 7-Zip (within 0.1% either way), with 4-16% more memory to pack.
- Deflate recompression: gzip files written by GNU gzip (not zlib) are not matched, nor are streams in files that are not PDF, zip, gzip or PNG by their first bytes. On a folder of gzip files (30.5 MB, mostly packed programs) E8 is level with 7-Zip on size (under 2 KB behind, 0.006%), and `max` needs 6% more memory to pack than 7-Zip `-mx9` (as before recompression). PNG pictures are left packed outside `ultra`, where writing them again takes longer than 7-Zip's unpacking: `max` is 0.19% bigger than 7-Zip `-mx9` on 890 icons and pictures. `.7z` output cannot hold recompressed streams (PDF documents as `.7z`: 0.04% bigger than 7-Zip's archive, as before).
- Predicted sound and pictures unpack at the speed they pack (about 40 MB/s a core): 0.8-1.0 s for the 122-227 MB test samples, against 0.3 s with the byte delta used before and 1.1-2.0 s for 7-Zip. `fast` and `.7z` output keep the delta. Lossless WebP makes the test pictures 3% smaller than E8 (44.0 MB against 45.5 MB), in 21 s instead of 0.9 s. Not predicted: floating-point sound, pictures with 16 bits a sample, palettes, planar TIFF.
- Other formats: no RAR, no multi-volume 7z/zip, no xattrs; macOS `._*` metadata files in tars are extracted as plain files.
- `.7z` output: a text file over 1 GiB in `ultra` goes through PPMd only.
- The quick test of already-compressed files reads them once more than packing does. Up to 4 GiB of such
  files it looks at all of them; above that at an evenly spread part, about 4 GiB in total.
- 7-Zip unpacks the default `.7z` of one .NET app (x64 and ARM64 builds of the same libraries) in 2.0 s
  instead of its own archive's 1.7 s. See [bench/results.md](bench/results.md).
- Ideas: content-defined chunking dedup (partial duplicates), trained zstd dictionaries for many tiny files,
  a context-mixing coder for text in `ultra`, a zstd-19-class mode between `fast` and `default`.

## License

E8 is licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT),
at your option. Unless you explicitly state otherwise, any contribution you submit for inclusion in E8 shall be
dual licensed as above, without any additional terms or conditions.
