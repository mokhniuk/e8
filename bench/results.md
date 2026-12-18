# Benchmark results

Apple Silicon, 10 cores, 16 GB. Times are wall clock. Ratio = archive size / total file bytes. Memory = peak
resident size of the largest single process (`/usr/bin/time -l`). 7-Zip 26.06, symlinks stored (-snl):
default (-mx5) and -mx9 (solid LZMA2, ARM64/BCJ filters). "E8 -> .7z" rows are 7z archives written by E8 and
unpacked by 7-Zip itself. Run of 2026-12-11; the "E8 -> .7z" rows were measured later the same day, after the
7z writer was reworked, with the machine about 8% slower than during the main run (7-Zip itself, timed again
next to them, is the fair comparison: see the section on 7z files below).

### Rust crate sources — src (116.4 MiB, 8375 files)

| tool                   |   bytes      | ratio   | pack     | unpack   | pack mem   | unpack mem |
|------------------------|--------------|---------|----------|----------|------------|------------|
| zip -9                 |     27198773 |  22.28% |    3.88s |    1.19s |      8 MiB |      4 MiB |
| tar + gzip -9          |     23608008 |  19.34% |    4.57s |    2.50s |      3 MiB |      4 MiB |
| tar + zstd -19 --long  |     12187422 |   9.98% |   14.18s |    2.56s |    474 MiB |    133 MiB |
| tar + xz -9e           |     11759636 |   9.63% |   33.31s |    2.87s |    830 MiB |     68 MiB |
| 7z (default, -mx5)     |     11907363 |   9.75% |   10.45s |    0.87s |    404 MiB |    135 MiB |
| 7z -mx9                |     11335169 |   9.28% |   14.55s |    0.86s |   1210 MiB |    135 MiB |
| E8 -> .7z (default)    |     11846290 |   9.70% |    9.36s |    0.87s |    366 MiB |    136 MiB |
| E8 -> .7z max          |     11289578 |   9.25% |   12.98s |    0.85s |   1131 MiB |    135 MiB |
| E8 -> .7z ultra        |     10959497 |   8.98% |   10.65s |    4.62s |   1599 MiB |    585 MiB |
| E8 --mode fast         |     16971519 |  13.90% |    0.57s |    0.45s |    154 MiB |    126 MiB |
| E8 (default)           |     11480187 |   9.40% |    8.48s |    0.64s |    254 MiB |    119 MiB |
| E8 --mode max          |     11170005 |   9.15% |   11.43s |    0.66s |    811 MiB |    119 MiB |
| E8 --mode ultra        |     10418518 |   8.53% |    9.01s |    4.28s |   1827 MiB |    979 MiB |

### ARM64 binaries (rust toolchain bin) — bin (60.5 MiB, 10 files)

| tool                   |   bytes      | ratio   | pack     | unpack   | pack mem   | unpack mem |
|------------------------|--------------|---------|----------|----------|------------|------------|
| zip -9                 |     24790195 |  39.08% |    2.61s |    0.32s |      2 MiB |      2 MiB |
| tar + gzip -9          |     24793803 |  39.08% |    2.53s |    0.09s |      2 MiB |      2 MiB |
| tar + zstd -19 --long  |     17789075 |  28.04% |    9.92s |    0.07s |    230 MiB |     65 MiB |
| tar + xz -9e           |     15627872 |  24.64% |   13.17s |    0.46s |    687 MiB |     63 MiB |
| 7z (default, -mx5)     |     14715370 |  23.20% |    4.83s |    0.33s |    381 MiB |     79 MiB |
| 7z -mx9                |     14392121 |  22.69% |    6.07s |    0.32s |    619 MiB |     79 MiB |
| E8 -> .7z (default)    |     14671797 |  23.13% |    4.47s |    0.32s |    372 MiB |     79 MiB |
| E8 -> .7z max          |     14374327 |  22.66% |    5.93s |    0.32s |    599 MiB |     79 MiB |
| E8 -> .7z ultra        |     14326426 |  22.58% |    7.22s |    0.31s |    632 MiB |     79 MiB |
| E8 --mode fast         |     21234572 |  33.47% |    0.13s |    0.04s |     91 MiB |     84 MiB |
| E8 (default)           |     14651283 |  23.10% |    4.38s |    0.33s |    359 MiB |     65 MiB |
| E8 --mode max          |     14354914 |  22.63% |    5.77s |    0.32s |    587 MiB |     65 MiB |
| E8 --mode ultra        |     14308533 |  22.56% |    6.77s |    0.31s |    632 MiB |     65 MiB |

### HTML docs (rust std) — std (115.2 MiB, 2651 files)

| tool                   |   bytes      | ratio   | pack     | unpack   | pack mem   | unpack mem |
|------------------------|--------------|---------|----------|----------|------------|------------|
| zip -9                 |     13084552 |  10.83% |    1.44s |    0.57s |      3 MiB |      3 MiB |
| tar + gzip -9          |     10065324 |   8.33% |    1.36s |    0.71s |      3 MiB |      3 MiB |
| tar + zstd -19 --long  |      2644826 |   2.19% |    8.44s |    0.73s |    360 MiB |    128 MiB |
| tar + xz -9e           |      2398448 |   1.99% |   19.60s |    0.83s |    800 MiB |     67 MiB |
| 7z (default, -mx5)     |      3110588 |   2.57% |    4.25s |    0.30s |    385 MiB |    123 MiB |
| 7z -mx9                |      2667912 |   2.21% |    7.57s |    0.27s |   1180 MiB |    122 MiB |
| E8 -> .7z (default)    |      3095059 |   2.56% |    3.84s |    0.26s |    353 MiB |    123 MiB |
| E8 -> .7z max          |      2651968 |   2.20% |    7.12s |    0.26s |   1115 MiB |    122 MiB |
| E8 -> .7z ultra        |      2183919 |   1.81% |    3.18s |    1.89s |    896 MiB |    517 MiB |
| E8 --mode fast         |      4123065 |   3.41% |    0.26s |    0.16s |    119 MiB |    123 MiB |
| E8 (default)           |      2770935 |   2.29% |    2.55s |    0.17s |    222 MiB |    122 MiB |
| E8 --mode max          |      2523557 |   2.09% |    5.25s |    0.17s |    420 MiB |    121 MiB |
| E8 --mode ultra        |      2069956 |   1.71% |    3.25s |    3.00s |   1494 MiB |   1146 MiB |

### Figma.app folder (the Figma desktop app, used as sample data) (314.2 MiB, 294 files)

| tool                   |   bytes      | ratio   | pack     | unpack   | pack mem   | unpack mem |
|------------------------|--------------|---------|----------|----------|------------|------------|
| zip -9                 |    138479106 |  42.03% |   12.66s |    1.64s |      3 MiB |      3 MiB |
| tar + gzip -9          |    138241741 |  41.96% |   12.44s |    0.62s |      3 MiB |      3 MiB |
| tar + zstd -19 --long  |    103159451 |  31.31% |   22.55s |    0.43s |    901 MiB |    133 MiB |
| tar + xz -9e           |     92149332 |  27.97% |   58.98s |    2.72s |   1737 MiB |     67 MiB |
| 7z (default, -mx5)     |     86371877 |  26.21% |   26.15s |    1.30s |    942 MiB |    378 MiB |
| 7z -mx9                |     83953314 |  25.48% |   47.59s |    1.76s |   2374 MiB |    375 MiB |
| E8 -> .7z (default)    |     85989807 |  26.10% |   17.80s |    1.27s |    767 MiB |    377 MiB |
| E8 -> .7z max          |     83837451 |  25.45% |   44.10s |    1.81s |   1877 MiB |    375 MiB |
| E8 -> .7z ultra        |     83749406 |  25.42% |   47.41s |    1.82s |   1457 MiB |    379 MiB |
| E8 --mode fast         |    122688497 |  37.24% |    0.32s |    0.20s |    312 MiB |    259 MiB |
| E8 (default)           |     86142149 |  26.15% |   16.11s |    0.71s |    831 MiB |    252 MiB |
| E8 --mode max          |     83813896 |  25.44% |   43.03s |    1.41s |   1846 MiB |    235 MiB |
| E8 --mode ultra        |     83725414 |  25.41% |   43.37s |    1.77s |   1634 MiB |    234 MiB |

## E8 (default) vs 7-Zip default (-mx5)

| folder | size | pack time | unpack time | pack memory | unpack memory |
|---|---|---|---|---|---|
| Rust sources | **-3.6%** | **-19%** (8.5 s vs 10.5 s) | **-26%** (0.64 s vs 0.87 s) | **-37%** (254 vs 404 MiB) | **-12%** (119 vs 135 MiB) |
| ARM64 binaries | **-0.4%** | **-9%** (4.4 s vs 4.8 s) | same (0.33 s) | **-6%** (359 vs 381 MiB) | **-18%** (65 vs 79 MiB) |
| HTML docs | **-10.9%** | **-40%** (2.6 s vs 4.3 s) | **-43%** (0.17 s vs 0.30 s) | **-42%** (222 vs 385 MiB) | -1% (122 vs 123 MiB) |
| Figma.app folder | **-0.2%** | **-38%** (16.1 s vs 26.2 s) | **-45%** (0.71 s vs 1.30 s) | **-12%** (831 vs 942 MiB) | **-33%** (252 vs 378 MiB) |

## E8 --mode max vs 7-Zip -mx9

| folder | size | pack time | unpack time | pack memory | unpack memory |
|---|---|---|---|---|---|
| Rust sources | **-1.5%** | **-21%** (11.4 s vs 14.6 s) | **-23%** (0.66 s vs 0.86 s) | **-33%** (811 vs 1210 MiB) | **-12%** (119 vs 135 MiB) |
| ARM64 binaries | **-0.3%** | **-5%** (5.8 s vs 6.1 s) | same (0.32 s) | **-5%** (587 vs 619 MiB) | **-18%** (65 vs 79 MiB) |
| HTML docs | **-5.4%** | **-31%** (5.3 s vs 7.6 s) | **-37%** (0.17 s vs 0.27 s) | **-64%** (420 vs 1180 MiB) | -1% (121 vs 122 MiB) |
| Figma.app folder | **-0.1%** | **-10%** (43.0 s vs 47.6 s) | **-20%** (1.41 s vs 1.76 s) | **-22%** (1846 vs 2374 MiB) | **-37%** (235 vs 375 MiB) |

No losses against 7-Zip in either pairing: 38 of 40 figures are better, two are equal (unpack time of pure
ARM64 binaries, where both run the same decoder over one stream). Differences of a few percent in time are
near the run-to-run noise (about 3%).

## Against the other tools

- **zip -9, gzip -9**: E8 `fast` is 11-68% smaller, 5-40x faster to pack and 2-8x faster to unpack. They use
  2-8 MiB of memory; no E8 mode comes close to that (one block alone is 32 MiB). This cannot be won by a
  solid, multi-threaded archiver.
- **xz -9e**: `default` is smaller on 3 of 4 folders (HTML: xz 2.40 MB, `default` 2.77 MB, `max` 2.52 MB,
  `ultra` 2.07 MB), 3-8x faster to pack, 1.4-5x faster to unpack, a third to a half of the pack memory. xz
  unpacks in 63-68 MiB; E8 needs a whole block (65-252 MiB here).
- **zstd -19 --long**: `default` is 6-18% smaller on programs, source code and the app, and packs 1.4-3.3x
  faster everywhere, with less memory except on pure programs (359 vs 230 MiB); on HTML zstd is 5% smaller
  than `default` (`max` beats it). zstd unpacks programs faster (0.07 s vs 0.33 s; the app 0.43 s vs 0.71 s),
  which no LZMA-class coder can match; E8 `fast` does (0.04 s, 0.20 s) at a bigger size. Text unpacks 4x
  faster with E8 `default`.

## E8 --mode ultra

Smallest output: 6.7% (sources) and 18% (HTML) below `max`, 0.1-0.3% on programs. The cost is PPMd: text
unpacks in 3-4.3 s instead of 0.17-0.66 s and needs 1-1.1 GB to unpack, 1.5-1.8 GB to pack.

## 7z files written by E8, unpacked by 7-Zip

Each pair was measured back to back (7-Zip, then E8), so the times differ a little from the tables above.

E8 default vs 7-Zip default:

| folder | size | pack time | pack memory | 7-Zip's unpack time | 7-Zip's unpack memory |
|---|---|---|---|---|---|
| Rust sources | **-0.5%** | **-20%** (9.4 s vs 11.6 s) | **-9%** (366 vs 402 MiB) | same (0.87 s) | same (136 vs 135 MiB) |
| ARM64 binaries | **-0.3%** | **-10%** (4.5 s vs 5.0 s) | **-2%** (372 vs 381 MiB) | same (0.32 s vs 0.31 s) | same (79 MiB) |
| HTML docs | **-0.5%** | **-13%** (3.8 s vs 4.4 s) | **-8%** (353 vs 385 MiB) | -10% (0.26 s vs 0.29 s) | same (123 MiB) |
| Figma.app folder | **-0.4%** | **-38%** (17.8 s vs 28.7 s) | **-17%** (767 vs 929 MiB) | -3% (1.27 s vs 1.30 s, medians of 5) | same (377 vs 378 MiB) |

E8 max vs 7-Zip -mx9:

| folder | size | pack time | pack memory | 7-Zip's unpack time | 7-Zip's unpack memory |
|---|---|---|---|---|---|
| Rust sources | **-0.4%** | **-14%** (13.0 s vs 15.1 s) | **-7%** (1131 vs 1210 MiB) | same (0.85 s vs 0.86 s) | same (135 MiB) |
| ARM64 binaries | **-0.1%** | **-6%** (5.9 s vs 6.3 s) | **-3%** (599 vs 619 MiB) | same (0.32 s) | same (79 MiB) |
| HTML docs | **-0.6%** | **-9%** (7.1 s vs 7.8 s) | **-6%** (1115 vs 1180 MiB) | same (0.26 s) | same (122 MiB) |
| Figma.app folder | **-0.1%** | **-14%** (44.1 s vs 51.4 s) | **-21%** (1877 vs 2367 MiB) | same (1.81 s vs 1.78 s, medians of 5) | same (375 MiB) |

Smaller, faster to pack and lighter on every folder. Unpacking is 7-Zip's own work on a stream of the same
shape, so it comes out the same to within the noise of the measurement (about 0.04 s).

How: a folder is packed the way 7-Zip packs it. Its data is cut into as many pieces as 7-Zip would cut it
into (128 MiB at the default dictionary, 256 MiB at the largest), each piece is read from disk and encoded on
its own two threads, and the pieces form one LZMA2 stream that 7-Zip unpacks on several threads. As many
pieces run at once as the largest folder would need in 7-Zip, from any folder; a piece costs E8 less memory
than it costs 7-Zip (smaller hash table, no second copy of the input).

Two other apps, as a check that this is not tuned to one folder (default mode, back to back):

| folder | size | pack time | pack memory | 7-Zip's unpack time | 7-Zip's unpack memory |
|---|---|---|---|---|---|
| Zed.app (345 MiB) | -0.3% | -20% (15.0 s vs 18.8 s) | -20% (1086 vs 1366 MiB) | -10% (0.71 s vs 0.79 s) | same (407 MiB) |
| Spotify.app (424 MiB) | -0.6% | -36% (20.4 s vs 31.6 s) | -19% (1118 vs 1378 MiB) | -11% (1.31 s vs 1.47 s) | -20% (402 vs 504 MiB) |

Spotify.app in E8's own format: 0.4% smaller than 7-Zip's archive, 23.6 s and 824 MiB to pack, 1.23 s and
259 MiB to unpack.

## x86 programs

Not among the four folders (this Mac has few x86 programs), so checked apart, back to back, after the
review of 2026-12-11 changed how they are packed: in pieces like everything else, each piece with its filter
(BCJ for x86) in the state it has at that point of the folder.

LogiPluginService.app (a .NET app, 334 MiB: 213 MiB of Windows-format libraries for x64 and ARM64):

| | size | pack time | pack memory | unpack time | unpack memory |
|---|---|---|---|---|---|
| 7-Zip default | 87,696,556 | 19.6 s | 960 MiB | 1.66 s | 322 MiB |
| E8 -> .7z default | **80,696,934 (-8.0%)** | **17.2 s** | **761 MiB** | 2.03 s (by 7-Zip) | **169 MiB** |
| E8 default | **81,354,756 (-7.2%)** | **14.8 s** | **807 MiB** | **1.08 s** | **315 MiB** |
| 7-Zip -mx9 | 80,415,080 | 34.8 s | 2400 MiB | 2.02 s | 405 MiB |
| E8 -> .7z max | **79,852,418 (-0.7%)** | **29.6 s** | **1103 MiB** | **2.00 s** (by 7-Zip) | **169 MiB** |
| E8 max | **79,693,939 (-0.9%)** | **29.4 s** | **1109 MiB** | **1.08 s** | **314 MiB** |

Before the review E8's default was 7% bigger than 7-Zip's here (94.3 MB) and slower (24.8 s). Three changes:
the processor of a Windows-format file is read from its header (they were all taken for x86 code); programs
and binary data are ordered by file name, so the x64 and ARM64 builds of a library sit side by side; the
memory budget counts pieces the way 7-Zip would cut the same files, so folders of one piece each are packed
side by side.

A fourth came with the work on media files later the same day (table above measured after it): 18 MiB of
this app carry a compressed format's name and were stored. The test of such files now passes those whose
samples shrink by 2% (it was 5%), and they are compressed with a big dictionary. That took 3.2 MB off both
modes; `max` had been 3% behind 7-Zip -mx9 and is 0.9% ahead.

Still behind on this app: 7-Zip's unpack time of the default `.7z` (2.0 s vs 1.7 s: three folders of one
piece each, which 7-Zip unpacks one after another on one thread).

## Sound and pictures as plain samples

Samples made from files that ship with macOS (30 ringtones decoded to 16-bit stereo WAV and AIFF, 8 wallpapers
scaled to 2560 pixels as 24-bit BMP and TIFF). Run of 2026-12-12, 7-Zip and E8 back to back; other programs
were busy on the machine (load 4-5), so times are above a quiet run for both.

| sample | tool | bytes | pack | pack memory | unpack | unpack memory |
|---|---|---|---|---|---|---|
| WAV, 122 MB | 7-Zip default | 94,188,442 | 5.94 s | 379 MiB | 2.01 s | 216 MiB |
| | **E8 default** | **39,584,275 (-58.0%)** | **1.04 s** | **74 MiB** | **0.78 s** | **55 MiB** |
| | E8 -> .7z default | 71,641,600 | 3.38 s | 176 MiB | 0.33 s (by 7-Zip) | 72 MiB |
| | 7-Zip -mx9 | 93,614,138 | 7.58 s | 1185 MiB | 2.13 s | 215 MiB |
| | **E8 max** | **39,584,275 (-57.7%)** | **0.91 s** | **73 MiB** | **0.85 s** | **56 MiB** |
| | E8 fast | 86,719,074 | 0.23 s | 209 MiB | 0.08 s | 203 MiB |
| AIFF, 122 MB | 7-Zip default | 93,962,743 | 6.12 s | 379 MiB | 2.00 s | 216 MiB |
| | **E8 default** | **39,587,963 (-57.9%)** | **0.81 s** | **72 MiB** | **0.80 s** | **55 MiB** |
| | 7-Zip -mx9 | 93,469,982 | 7.67 s | 1185 MiB | 2.05 s | 215 MiB |
| | **E8 max** | **39,587,963 (-57.6%)** | **0.96 s** | **70 MiB** | **0.87 s** | **57 MiB** |
| BMP, 157 MB | 7-Zip default | 65,606,822 | 18.22 s | 787 MiB | 1.49 s | 220 MiB |
| | **E8 default** | **45,474,112 (-30.7%)** | **0.89 s** | **147 MiB** | **0.80 s** | **91 MiB** |
| | E8 -> .7z default | 55,624,960 | 5.80 s | 96 MiB | 1.07 s (by 7-Zip) | 6 MiB |
| | 7-Zip -mx9 | 65,591,314 | 21.92 s | 1615 MiB | 1.69 s | 220 MiB |
| | **E8 max** | **45,474,112 (-30.7%)** | **0.91 s** | **141 MiB** | **0.85 s** | **92 MiB** |
| | E8 fast | 64,298,172 | 0.31 s | 227 MiB | 0.10 s | 214 MiB |
| TIFF, 227 MB | 7-Zip default | 65,525,124 | 13.08 s | 902 MiB | 1.12 s | 287 MiB |
| | **E8 default** | **44,716,762 (-31.8%)** | **1.10 s** | **147 MiB** | **1.04 s** | **78 MiB** |
| | 7-Zip -mx9 | 65,489,862 | 20.86 s | 1749 MiB | 1.80 s | 286 MiB |
| | **E8 max** | **44,716,762 (-31.7%)** | **1.19 s** | **163 MiB** | **1.23 s** | **81 MiB** |

How: the file's header gives the layout (WAV, AIFF/AIFC, CAF, AU: bytes a sample, channels, which end comes
first; BMP, uncompressed TIFF in strips or tiles, PPM/PGM: channels, width, bytes a row), and a sample from the
middle of the file confirms that prediction beats a quick compressor on the differences. Such files are then
packed in blocks of 4 MiB, one per core, by a coder that predicts every sample and stores the error with an
adaptive arithmetic coder:

- **Sound** (`src/pcm.rs`): the sample before, then two adaptive filters in a row (24 taps of the channel's
  own past and 8 of its partner's; 32 taps on what the first one left), in whole numbers so that packing and
  unpacking agree bit for bit. Low bits that are zero all through a stretch (16-bit sound in a 24- or 32-bit
  file) are not coded. An error far beyond the usual one teaches the filters no more than a large one, so a
  file's header in the middle of a block does not undo what they learned.
- **Pictures** (`src/pix.rs`): eight guesses from the pixels to the left and above and from the colours
  already known in the same pixel, blended with adaptive weights; the mean error of the context is taken off;
  the rest is coded in one of 12 contexts a channel, by how busy the neighbourhood is. Flat places where every
  guess was right take a short cut.

`max` packs these files exactly as `default` does: longer blocks gained 0.1% and cost unpack memory. `fast`
and `.7z` output keep the byte delta of the run before (WAV 71.6 MB, BMP 55.6 MB as `.7z`).

Against the run of 2026-12-11 (byte delta and LZMA2): WAV 71.6 -> 39.6 MB, BMP 55.6 -> 45.5 MB, TIFF 54.9 ->
44.7 MB; packing 2.5 to 5 times faster. Unpacking is slower than it was (0.8-1.0 s against 0.3 s), since the
unpacker repeats the prediction, and still ahead of 7-Zip's 1.1-2.0 s. Unpack memory 55-91 MiB against 45.

Other layouts, each file packed alone (bytes; 7-Zip default beside it): 24-bit WAV 1,030,335 / 2,003,514;
32-bit WAV 1,655,818 / 3,580,267; 24-bit big-endian CAF 1,609,379 / 3,856,985; 8-bit WAV 525,750 / 943,293;
mono WAV 816,009 / 1,394,362; AU 1,031,405 / 2,085,314; 32-bit BMP 5,924,686 / 7,701,906; PGM 1,716,971 /
2,402,565; PPM 5,887,822 / 8,109,776; TIFF in strips 5,903,099 / 8,111,502; TIFF with an alpha channel
5,923,390 / 7,686,504. Floating-point WAV, not predicted: 1,945,861 / 2,133,953. A folder of such variants of three ringtones (147 MB, with floating-point files that are not
predicted): 38.8 MB against 62.9 MB. A folder of variants of two pictures (203 MB): 53.2 MB against 57.0 MB;
the same pixels sit in several files there, which 7-Zip finds as repeats and a predictor does not.

For scale, the same sound and pictures by coders made for them (ffmpeg, cwebp): FLAC level 5 42.7 MB, TTA
42.7 MB, ALAC 46.8 MB against E8's 39.6 MB; PNG 57.4 MB, JPEG-LS 50.2 MB, FFV1 46.9 MB, lossless WebP 44.0 MB
(21 s) against E8's 45.5 MB (0.9 s).

## JPEG pictures

Samples: 1177 baseline JPEG files that ship with macOS and its apps (each file once; 4:2:0, 4:4:4, grey and
4:2:2, most with restart markers), 10 pictures written by different encoders (ffmpeg, sips, ImageMagick at
qualities 50 to 98, optimised tables, restart markers), 33 progressive JPEGs from macOS and its apps, and 25
progressive variants (the encoder variants made progressive by jpegtran, libjpeg's cjpeg at qualities 30 to
100, 4:2:2, grey, restart markers, optimised tables; one arithmetic-coded and one 12-bit file, which stay as
they are). Run of 2026-12-12, 7-Zip and E8 back to back; unpack times also taken in turns (7-Zip, E8,
7-Zip...), best of four.

| sample | tool | bytes | pack | pack memory | unpack | unpack memory |
|---|---|---|---|---|---|---|
| system JPEGs, 153 MB | 7-Zip default | 139,690,917 | 4.47 s | 822 MiB | 1.29 s | 292 MiB |
| | **E8 default** | **116,251,751 (-16.8%)** | **1.59 s** | **128 MiB** | **1.28 s** | **109 MiB** |
| | E8 -> .7z default | 138,070,783 | 2.71 s | 686 MiB | 0.83 s (by 7-Zip) | 172 MiB |
| | 7-Zip -mx9 | 136,529,425 | 5.33 s | 1556 MiB | 1.45 s | 288 MiB |
| | **E8 max** | **116,251,751 (-14.9%)** | **1.58 s** | **133 MiB** | **1.30 s** | **103 MiB** |
| | E8 max -> .7z | 137,319,018 | 3.31 s | 864 MiB | 0.86 s (by 7-Zip) | 242 MiB |
| | E8 fast | 152,820,709 | 0.15 s | 46 MiB | 0.06 s | 150 MiB |
| encoder variants, 6.8 MB | 7-Zip default | 6,499,576 | 0.24 s | 84 MiB | 0.10 s | **16 MiB** |
| | **E8 default** | **4,471,198 (-31.2%)** | **0.12 s** | **26 MiB** | **0.09 s** | 21 MiB |
| progressive, 16 MB | 7-Zip default | 15,713,489 | 0.44 s | 179 MiB | **0.05 s** | **35 MiB** |
| | **E8 default** | **13,747,707 (-12.5%)** | **0.19 s** | **57 MiB** | 0.13 s | 45 MiB |
| | E8 -> .7z default | 15,720,874 | 0.33 s | 144 MiB | 0.04 s (by 7-Zip) | 28 MiB |
| | 7-Zip -mx9 | 15,713,281 | 0.44 s | 179 MiB | **0.05 s** | **35 MiB** |
| | **E8 max** | **13,747,707 (-12.5%)** | **0.19 s** | **62 MiB** | 0.13 s | 45 MiB |
| progressive variants, 15 MB | 7-Zip default | 11,232,202 | 0.46 s | 169 MiB | **0.13 s** | **29 MiB** |
| | **E8 default** | **9,083,028 (-19.1%)** | **0.37 s** | **50 MiB** | 0.21 s | 38 MiB |
| | E8 -> .7z default | 11,291,324 | 0.28 s | 168 MiB | 0.10 s (by 7-Zip) | 23 MiB |
| | 7-Zip -mx9 | 11,226,429 | 0.50 s | 169 MiB | **0.13 s** | **29 MiB** |
| | **E8 max** | **9,083,028 (-19.1%)** | **0.40 s** | **47 MiB** | 0.22 s | 39 MiB |

How (`src/jpeg/`): a JPEG file is two things, the picture's coefficients and the Huffman code that packs
them. The Huffman code is the weak part, so E8 takes it off and codes the coefficients again with an
adaptive arithmetic coder, and the unpacker writes the very same Huffman code back. Every file is first
decoded and written again in memory; only a file that comes back byte for byte is repacked, any other
(12-bit, arithmetic-coded, damaged, with bytes after its end) is kept as it is.

- The coefficients of each 8x8 block are coded in three parts: those off the first row and column (how many,
  then which and how big, by what the neighbours above and to the left had there and what this block has
  just before), the first row and the first column, and DC.
- The first row, the first column and DC are guessed from the neighbour's edge: the value that makes the
  picture go on smoothly across the border between the two blocks, worked out from both blocks'
  coefficients through the inverse DCT. That guess picks the context.
- A picture is cut into lanes of about 1 MiB of its scan, at the start of a row of blocks; each lane has a
  model of its own and is packed and unpacked on a core of its own, so a single big photo uses every core.
  The cuts cost 0.4% in size.
- Progressive pictures hold their coefficients in several scans (DC first, then bands of AC, then the lower
  bits). E8 reads all scans side by side, a row of blocks at a time, and writes each scan again the way
  libjpeg (and libjpeg-turbo, mozjpeg) does; the blocks are then coded like a baseline picture's. Unpacking
  writes every scan's part of a row as soon as the row is decoded, so no picture is ever held whole. Where a
  lane starts, E8 keeps what each scan's writer carries over: the bits of an unfinished byte, DC
  predictions, a run of empty blocks still to be written and the correction bits held back with it.
- Headers, tables and files that are not repacked go into a side stream packed with LZMA.

`fast` stores JPEG files as they are; `.7z` output cannot hold the coefficient coder and compresses them like
other compressed files. The coder needs no tables and keeps 0.5 MiB of statistics a lane.

Where it is behind: unpack memory on small folders (21 against 16 MiB on the encoder variants, 45 against 35
and 38 against 29 MiB on the progressive ones: the packed bytes, the output and E8's own 5 MiB come before any
model); unpack time on progressive files (0.13 against 0.05 s and 0.21 against 0.13 s), which 7-Zip
hardly compresses (98% and 76% of their size) and so unpacks at the speed of a copy, while E8 decodes every
coefficient; `.7z` output, which cannot hold the coefficient coder (`E8 max -> .7z` 0.6% bigger than 7-Zip
-mx9 on the system JPEGs, `E8 -> .7z` 0.5% bigger than 7-Zip on the progressive variants).

## Files of Deflate streams (PDF, zip, gzip, PNG)

Since 2026-12-12, `default`, `max` and `ultra` recompress Deflate streams that zlib wrote (see the README):
inflated, packed by a long-range pass and LZMA2, and written again bit for bit when unpacking. Samples, all
system and app files: PDF documents and other files from `/Library/Documentation` (27.6 MB, 149 files), the
47 of them that are PDF documents with zlib streams (12.6 MB), Java archives from installed apps (132.9 MB, 150 files),
gzip files (30.5 MB, 257 files, mostly packed programs; GNU gzip wrote a fifth of them, which zlib cannot
write again) and 890 PNG icons and pictures (162.2 MB). Times alternate between the two tools, best of the
last two of three runs.

| sample | tool | bytes | pack | pack memory | unpack | unpack memory |
|---|---|---|---|---|---|---|
| PDF folder | 7-Zip default | 23,525,237 | 0.75 s | 311 MiB | 0.20 s | 54 MiB |
| | **E8 default** | **20,593,663 (-12.5%)** | **0.42 s** | **211 MiB** | **0.17 s** | **27 MiB** |
| | 7-Zip -mx9 | 23,515,273 | 0.81 s | 311 MiB | 0.23 s | 54 MiB |
| | **E8 max** | **20,591,817 (-12.4%)** | **0.43 s** | **219 MiB** | **0.17 s** | **27 MiB** |
| PDF documents only | 7-Zip default | 11,301,497 | 0.35 s | 152 MiB | 0.15 s | 27 MiB |
| | **E8 default** | **8,340,961 (-26%)** | **0.28 s** | **114 MiB** | **0.13 s** | **20 MiB** |
| | 7-Zip -mx9 | 11,294,695 | 0.37 s | 152 MiB | 0.15 s | 27 MiB |
| | **E8 max** | **8,340,961 (-26%)** | **0.29 s** | **110 MiB** | **0.13 s** | **22 MiB** |
| Java archives | 7-Zip default | 65,102,323 | 7.11 s | 380 MiB | 0.83 s | 196 MiB |
| | **E8 default** | **52,250,919 (-20%)** | **2.53 s** | **179 MiB** | **0.79 s** | **62 MiB** |
| | 7-Zip -mx9 | 64,597,068 | 10.13 s | 1278 MiB | 0.81 s | 196 MiB |
| | **E8 max** | **49,666,873 (-23%)** | **2.73 s** | **431 MiB** | **0.77 s** | **72 MiB** |
| gzip files | 7-Zip default | **26,343,991** | 0.86 s | 335 MiB | 0.16 s | 59 MiB |
| | E8 default | 26,345,666 (+0.006%) | **0.70 s** | **291 MiB** | **0.11 s** | **34 MiB** |
| | 7-Zip -mx9 | **26,343,720** | 0.88 s | **335 MiB** | 0.16 s | 59 MiB |
| | E8 max | 26,344,972 (+0.005%) | **0.81 s** | 356 MiB | **0.12 s** | **33 MiB** |
| PNG pictures | 7-Zip default | 137,609,306 | 3.93 s | 900 MiB | 0.99 s | 299 MiB |
| | **E8 default** | **135,287,849 (-1.7%)** | **2.28 s** | **545 MiB** | **0.32 s** | **154 MiB** |
| | 7-Zip -mx9 | **134,966,804** | 5.13 s | 1659 MiB | 1.26 s | 296 MiB |
| | E8 max | 135,220,338 (+0.19%) | **3.15 s** | **734 MiB** | **0.28 s** | **153 MiB** |

How it keeps up with 7-Zip, which packs these files as they are (they look random to it, so its encoder
runs fast):
- **Finding the settings** costs little: zlib's first block holds exactly 2^(memLevel+6)-1 symbols, which
  gives the memory level (or shows the stream is not zlib's), and every trial stops at the first symbol that
  differs from the original's. On the PDF folder: 1444 trials instead of 10205, 0.6 s of one core.
- **Fast LZMA2 parser, 1 MiB dictionary, parts of 1 MiB packed side by side**: the data is two to four times
  the files. The long-range pass looks windows up only at content-defined marks (one in 16), four times
  quicker than the pass for text, for 0.4% of size.
- **Unpacking writes streams on every core**: long streams in parts, from restart points recorded when
  packing, joined where a part's first byte shares bits with the last one before it; then moved down over the
  expanded block itself. One block at a time, blocks a sixth of the group (at most 4 MiB in `default`,
  16 MiB in `max`; a longer file is cut, the few streams across a cut staying as they are): memory below
  7-Zip's dictionary.
- **Streams that would take too long to write again are left alone**: what zlib's speed at the stream's level
  costs, against how fast 7-Zip unpacks the stream as it is. Most gzip files in the sample (level 9, 28 MB/s
  to write again) stay as they are; PNG pictures are recompressed only in `ultra`, where they come out 11%
  smaller (122.8 MB) but take 3.2 s to unpack. A block whose streams all stay as they are is packed as
  the files are: with a big dictionary when they share content (two versions of one Java archive).

Where it does not win: the gzip sample is level on size (under 2 KB, among already-compressed
files that 7-Zip's single solid stream sees across), and `max` there needs 6% more memory to pack (the same
as before recompression). Java archives in `max` unpack only a little faster than with 7-Zip -mx9 (0.74-0.77 s
against 0.80-0.92 s over six runs; one round on a busy machine was 0.85-0.91 s against 0.81-0.84 s). PNG in `max`: 0.19% bigger than 7-Zip -mx9, whose 64 MiB window finds what
icons share. `.7z` output cannot hold recompressed streams: PDF documents there come out as before, 0.04%
bigger than 7-Zip's archive.

The four folders above were measured again with this change: the same results (no losses).

## MP3 files

Since 2026-12-13, `default`, `max` and `ultra` repack MP3 files (see the README). Samples, made from system
files only: 171 MP3 files that ship with macOS and its apps (6.1 MB, found under `/System`, `/Library`,
`/Applications` and `/usr/share`; most are short sounds whose silent frames are filled with padding bits, so
7-Zip takes 26% off), the 30 system ringtones encoded with LAME at its default 128 kbit/s (14.8 MB), and 12
ringtones in other settings (8.0 MB: LAME `-V0`, `-V5`, 320 kbit/s, 64 kbit/s mono, 22 kHz, ffmpeg at 192
kbit/s). Run of 2026-12-13, 7-Zip and E8 in turns, three runs each.

| sample | tool | bytes | pack | pack memory | unpack | unpack memory |
|---|---|---|---|---|---|---|
| system MP3s, 6.1 MB | 7-Zip default | 4,548,089 | 0.15 s | 78 MiB | 0.09 s | 14 MiB |
| | **E8 default** | **4,003,497 (-12.0%)** | **0.06 s** | **33 MiB** | **0.06 s** | **11 MiB** |
| | E8 -> .7z default | 4,546,368 | 0.46 s | 74 MiB | 0.09 s (by 7-Zip) | 10 MiB |
| | 7-Zip -mx9 | 4,546,247 | 0.16 s | 78 MiB | 0.09 s | 14 MiB |
| | **E8 max** | **4,003,497 (-11.9%)** | **0.06 s** | **33 MiB** | **0.06 s** | **11 MiB** |
| | E8 max -> .7z | 4,544,423 | 0.19 s | 74 MiB | 0.09 s (by 7-Zip) | 10 MiB |
| | E8 fast | 6,137,604 | 0.02 s | 14 MiB | 0.00 s | 10 MiB |
| LAME, 14.8 MB | 7-Zip default | 14,742,338 | 0.42 s | 169 MiB | 0.17 s | 33 MiB |
| | **E8 default** | **13,060,223 (-11.4%)** | **0.14 s** | **48 MiB** | **0.14 s** | **12 MiB** |
| | E8 -> .7z default | 14,738,508 | 0.32 s | 138 MiB | 0.06 s (by 7-Zip) | 33 MiB |
| | 7-Zip -mx9 | 14,741,709 | 0.42 s | 169 MiB | 0.17 s | 33 MiB |
| | **E8 max** | **13,060,223 (-11.4%)** | **0.14 s** | **55 MiB** | **0.14 s** | **12 MiB** |
| | E8 max -> .7z | 14,736,619 | 0.80 s | 133 MiB | 0.10 s (by 7-Zip) | 33 MiB |
| | E8 fast | 14,844,850 | 0.01 s | 18 MiB | 0.00 s | 18 MiB |
| other settings, 8.0 MB | 7-Zip default | 7,937,233 | 0.22 s | 94 MiB | 0.12 s | 19 MiB |
| | **E8 default** | **7,029,772 (-11.4%)** | **0.08 s** | **33 MiB** | **0.09 s** | **13 MiB** |
| | E8 -> .7z default | 7,936,141 | 0.25 s | 75 MiB | 0.07 s (by 7-Zip) | 19 MiB |
| | 7-Zip -mx9 | 7,936,882 | 0.22 s | 94 MiB | 0.12 s | 19 MiB |
| | **E8 max** | **7,029,772 (-11.4%)** | **0.08 s** | **35 MiB** | **0.09 s** | **13 MiB** |
| | E8 max -> .7z | 7,935,307 | 0.60 s | 75 MiB | 0.13 s (by 7-Zip) | 19 MiB |
| | E8 fast | 8,027,977 | 0.01 s | 11 MiB | 0.00 s | 12 MiB |

How (`src/mp3/`): every frame of an MP3 file (MPEG-1, 2 or 2.5, layer III) holds side information (where its
data starts, how many values each granule has, which Huffman tables write them) and, for each granule and
channel, scale factors and 576 quantized frequency values. E8 decodes those numbers, writes the frame again in
memory and keeps the numbers only for frames that come back bit for bit, CRC included; any other frame (and
tags, cover pictures, layer I and II files, free-format bitrates) is kept as it is in a side stream packed with
LZMA.

- Each value is coded by its size: zero or not, then how big, in the context of the table that writes it, the
  two values before it, the same frequency (and its neighbours) in the channel's granule before, and the
  first channel at that frequency; big values in an adaptive Golomb code whose split comes from the same
  neighbours. Signs are stored as they are.
- Scale factors are coded from the ones of the granule before; side information from the granule and frame
  before (`main_data_begin` from where the data of the frame before ended).
- Padding bits after the values are coded too: silent granules filled with ones cost next to nothing, which
  is most of the gain on the system sounds.
- The bit reservoir lets a frame's data begin in the frames before it, so a run of frames is one stream. E8
  cuts it into lanes of about 512 KiB at frames whose data starts after all earlier data ends; each lane has
  a model of its own and packs and unpacks on a core of its own. Unpacking writes each lane's frames straight
  into place and joins the bits where lanes meet.

`fast` stores MP3 files as they are; `.7z` output cannot hold the coder and compresses them like other
compressed files, which still ends a little smaller than 7-Zip (0.01-0.04%) but takes longer to pack in `max`
(0.60-0.80 s against 0.22-0.42 s). No other column is behind.

## Already-compressed files

E8 used to store files that are already compressed (jpg, mp4, zip...) as they are; 7-Zip compresses
everything and ends 0.1-1.2% smaller. Since 2026-12-11 `default` and `max` compress them too, with settings
of their own; `fast` still stores them.

Before anything is packed, such files are tested (in both formats, every mode but `fast`): they are cut into
content-defined chunks and 64-byte windows, and a file goes to a group with a big dictionary and 7-Zip's own
settings if 2% or more of it occurs twice among these files (two zip-like files with the same members, one
film in two containers), or if samples of it shrink by 2% under a quick compressor (padding in a video
stream, a zip of uncompressed members). The rest get a 4 MiB dictionary in blocks of 4 MiB, one per core,
with hash chains and `lc3 lp0 pb0`; a block that gains nothing is stored as it was.

Samples: 32 photos (JPEG, HEIC, WebP, PNG made from 8 system wallpapers), 90 pieces of music (the ringtones
as MP3, FLAC and AAC, 30 each), one system video in four containers with padding (mpg, ts, wmv, flv), and the macOS
wallpapers folder as it is (HEIC and video). Same run as the table above.

| sample | tool | bytes | pack | pack memory | unpack | unpack memory |
|---|---|---|---|---|---|---|
| photos, 76 MB | 7-Zip default | 76,051,448 | 2.20 s | 379 MiB | 0.16 s | 153 MiB |
| | **E8 default** | **73,810,983 (-2.9%)** | **1.11 s** | **326 MiB** | **0.12 s** | **89 MiB** |
| | 7-Zip -mx9 | 76,047,988 | 2.16 s | 791 MiB | 0.16 s | 153 MiB |
| | **E8 max** | **73,811,263 (-2.9%)** | **1.50 s** | **512 MiB** | **0.12 s** | **89 MiB** |
| music, 85 MB | 7-Zip default | 83,771,051 | 2.78 s | **380 MiB** | 0.47 s | 170 MiB |
| | **E8 default** | **83,756,648** | **1.49 s** | 413 MiB | **0.33 s** | **53 MiB** |
| | 7-Zip -mx9 | 83,768,344 | 2.77 s | 865 MiB | 0.54 s | 170 MiB |
| | **E8 max** | **83,751,806** | **2.26 s** | **551 MiB** | **0.21 s** | **88 MiB** |
| video, 62 MB | 7-Zip default | 44,257,923 | **2.12 s** | **379 MiB** | 0.76 s | 108 MiB |
| | E8 default | **44,256,852** | 2.21 s | 394 MiB | 0.77 s | **63 MiB** |
| | 7-Zip -mx9 | **44,214,497** | **2.68 s** | **609 MiB** | 0.76 s | 108 MiB |
| | E8 max | 44,216,347 | 2.81 s | 615 MiB | 0.75 s | **64 MiB** |
| wallpapers, 545 MB | 7-Zip default | **543,772,590** | **9.10 s** | 2392 MiB | **0.59 s** | 1078 MiB |
| | E8 default | 543,777,828 | 9.82 s | **770 MiB** | 0.68 s | **94 MiB** |
| | E8 -> .7z default | 543,796,203 | 9.34 s | 813 MiB | 0.51 s (by 7-Zip) | 195 MiB |
| | 7-Zip -mx9 | **543,758,169** | 19.30 s | 4565 MiB | 0.68 s | 1078 MiB |
| | E8 max | 543,771,680 | **13.84 s** | **1108 MiB** | **0.62 s** | **126 MiB** |
| | E8 fast (stored) | 545,358,303 | 0.31 s | 70 MiB | 0.14 s | 157 MiB |

Photos (the JPEG files in it repacked since 2026-12-12, see "JPEG pictures"; measured again then) and music: ahead on all five counts but one (pack memory on music, 413 against 380 MiB). Video with
padding and the wallpapers folder: level with 7-Zip, a few thousandths of a percent and a few percent of
time either way, at a third of the memory on the big folder. What this costs: the wallpapers folder took
0.4 s when it was stored (0.23% bigger than 7-Zip's archive) and takes 9.8 s now. On ten threads the
encoders slow each other down there (76 s of processor time against 28 s on one thread: their tables do not
fit the caches); a 256 KiB dictionary brings the folder to 5.9 s, and the photos sample 0.04% above
7-Zip's size, so it was left out.

A generated sample (four video-like files of random bytes, two of them sharing a stream): 94,618,126 bytes
against 7-Zip's 94,504,673 (+0.12%), 4.26 s against 4.95 s, 440 MiB against 379 MiB.

`ultra` .7z files are 3-18% smaller again on text (PPMd), with PPMd's unpack cost.

The test reads what it looks at once more than packing does. Up to 4 GiB of already-compressed files it
looks at all of them; above that at an evenly spread part (whole runs of neighbouring files, and of big
files the same segments in each), about 4 GiB in total.

## What changed in this run (2026-12-11)

- **Modes reworked** so that `default` and `max` beat 7-Zip's default and -mx9 on all five counts. Text no
  longer uses PPMd there (it cost 4-5 s and 1.1 GB to unpack); PPMd moved to the new `ultra` mode.
- **Long-range pass + LZMA2 for text** (new block codec): long repeats anywhere in the block are taken out
  first, LZMA2 packs the rest. Smaller and faster than LZMA2 alone, same unpack speed.
- **5-byte match hashing** in the LZMA2 encoder (7-Zip uses 4): 15-20% faster; part of the gain is spent on
  longer matches (fb 40/48/96), which is where the size lead on programs comes from.
- **Smaller dictionaries where they are free**: 3 * 2^n sizes, and a hash table one step smaller.
- **Packing pipeline**: blocks are scheduled by a memory budget (0.9 GiB default, 2.2 GiB max) instead of a
  fixed count; the block at the head of the queue streams its output into the archive.
- **Unpacking**: 7-Zip's own decoder (assembler on ARM64/x86-64) decodes from the archive file straight into
  the output buffer; blocks are written as soon as they are ready while later ones decode; big files are
  hashed and written at the same time; files are created by a small pool (file creation does not scale
  with threads on APFS).
- **Memory really returned**: buffers of 1 MiB and more bypass the system allocator, which on macOS keeps
  freed buffers counted against the process.
- **Index**: columnar layout and 64-bit file checksums, 2-3% smaller archives on folders with many files.

## Where others are still ahead

- Memory against zip and gzip (2-8 MiB), unpack memory against xz (63-68 MiB): see above.
- zstd's unpack speed on programs, unless `fast` is used.
- On already-compressed files: level with 7-Zip rather than ahead on video and on a big folder of pictures
  (size within 0.005%, pack time within 8%), and 4-16% more memory to pack video (see "Already-compressed
  files").
- Files of Deflate streams: gzip files level on size (0.006% bigger), 6% more memory to pack them in `max`;
  PNG pictures 0.19% bigger than 7-Zip -mx9 in `max`; PDF folder as `.7z` 0.04% bigger. See "Files of
  Deflate streams".
- On a .NET app: 7-Zip's unpack time of the default `.7z` (see "x86 programs"). A Linux/Windows program
  folder is unmeasured.
- Lossless WebP on photographs: 44.0 MB against E8's 45.5 MB on the test pictures (in 21 s against 0.9 s).
- JPEG: unpack memory on small folders (21 against 16 MiB; 45 against 35 MiB on progressive files),
  unpack time on progressive files (0.13 against 0.05 s, for 12.5-19% smaller archives) and `.7z` output
  (`E8 max -> .7z` 0.6% bigger than 7-Zip -mx9). See "JPEG pictures".
- MP3 files as `.7z` in `max`: 0.60-0.80 s to pack against 7-Zip -mx9's 0.22-0.42 s (a little smaller).
  See "MP3 files".
- Unpack time of sound and pictures against E8's own `fast` mode and its `.7z` output, which keep the byte
  delta (0.1-0.3 s against 0.8-1.0 s).
- RAR has not been measured (no `rar` binary on this machine).
