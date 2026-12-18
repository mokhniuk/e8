# How archiving works (simple version)

## Packing

Imagine copying a book by hand. You notice "the dragon" appears 500 times, so instead of writing
it again you write a note: "go back 3 lines, copy 10 letters." That trick is **LZ** (named after its
inventors). Second trick: common letters get short codes, rare letters get long codes, like Morse code.
That is **entropy coding**. Every compressor does both. They differ in:

- **how far back they can look** for repeats (memory, called the *window* or *dictionary*), and
- **how cleverly they guess** what comes next (the *model*).

## Unpacking

Follow the notes: "copy 10 letters from 3 lines back." Like following a recipe. Packing has to *search*
for repeats; unpacking just *obeys*, so it is usually much faster.

## The archive

A box with: compressed file contents, a table of contents (which file is where, names, permissions,
dates), and a fingerprint (checksum) per file that proves nothing got damaged.

## Why zip, rar and 7z use what they use

| | zip (1989) | rar | 7z | E8 |
|---|---|---|---|---|
| looks back | 32 KB | up to GBs | 32 MB (default) to 256 MB | 32-192 MB (LZMA2), plus a long-range pass over the whole block (up to 256 MB) |
| files compressed | one by one | together (optional) | together | together, grouped by type |
| text model | Huffman | LZ + Huffman | LZMA | long-range pass + LZMA2; PPMd in `ultra` |
| strength | opens everywhere; grab one file fast | repair records | best common ratio | best ratio + fast modes |

- **zip**: built when computers had tiny memory, so it looks back one page and packs each file alone.
  Great for extracting one file and surviving damage; misses repeats between files. Universal support.
- **rar**: packs files together, can add repair data, closed source.
- **7z**: LZMA (huge memory + clever guessing), packs files together, special filters for program code.

## What E8 does differently

1. **Sorts before packing**: text with text, programs with programs, photos with photos.
2. **Stores identical files once.**
3. **Program filters**: rewrites jump/call addresses (x86, ARM64 BL + ADRP) so repeated calls look identical.
4. **Long-range pass for text**: before the main engine runs, long repeats from anywhere in the block
   (a second version of the same file, a page template) are replaced with "copy from X" notes. The main
   engine then only has to deal with text that is really new, so it finishes sooner *and* the result is smaller.
5. **7-Zip's own engine (LZMA2), tuned**: we look for repeats starting from 5 letters instead of 4. That is
   quicker, and we spend part of the saved time looking for longer repeats. Same engine, so unpacking is as
   fast as 7-Zip's; smaller output, less time.
6. **Careful with memory**: only as many blocks are packed at once as fit a fixed budget; packed data goes
   straight into the archive instead of waiting in memory; unpacking reads straight from the archive into
   the output. Memory we are done with goes back to the system at once.
7. **Skips already-compressed data** (jpg, mp4, zip): squeezing it again gains next to nothing and takes
   most of the time. First it checks two things, quickly: do some of these files hold the same content (two
   zips with the same picture inside), and is a file compressed only by name. Those are compressed after all.
8. **Guesses the next sample of sound and pictures**: in a WAV file or a BMP picture nothing repeats
   exactly, so looking for repeats finds little. But the next sample is nearly always close to what the
   ones before it suggest (a wave goes on as a wave, a pixel looks like its neighbours). E8 makes that
   guess, the same way when packing and unpacking, and stores only how far off it was: small numbers that
   take few bits. Sound comes out smaller than from FLAC, pictures smaller than PNG.
9. **Repacks JPEG photos**: a JPEG file stores its picture as numbers (how much of each pattern of light
   and dark is in each 8x8 square), packed with a simple code from the 1990s. E8 unpacks those numbers and
   packs them again with a much better coder, which guesses each number from the squares next to it; when
   unpacking it rebuilds the old code exactly, so the file comes back byte for byte. Photos come out about
   17% smaller than from 7-Zip, which can hardly shrink them at all. The same goes for progressive JPEGs
   (the kind web pages load blurry first, then sharp), whose numbers come in several passes: E8 reads
   all passes side by side and, when unpacking, writes them all again as it goes.
10. **Unpacks what zip packed, and packs it better**: PDF documents, Java archives, zip and gzip files
   and PNG pictures hold data packed with Deflate, the zip method from 1993. 7-Zip sees only noise there.
   E8 unpacks each piece and finds which zlib settings wrote it: zlib is the library nearly every program
   uses for Deflate, and it always writes the same bytes for the same input and settings. Then E8 packs the
   unpacked data with its own engine. When unpacking, it runs zlib's method again with those settings, on all
   cores, and gets the original bytes back exactly. Pieces that zlib did not write stay as they are. So do
   pieces that would take longer to rebuild than 7-Zip takes to unpack them (PNG pictures, except in
   `ultra`). PDF documents come out 12-26% smaller than from 7-Zip, Java archives 20-23%.
11. **Repacks MP3 music**: an MP3 file is a row of frames, each holding the sound of a few milliseconds as
   numbers (how loud each band of frequencies is), packed with fixed codes from the 1990s. E8 reads those
   numbers and packs them again with a coder that guesses each one from its neighbours, from the same
   frequency a moment earlier and from the other channel. When unpacking it writes every frame back exactly.
   Music comes out about 11% smaller than from 7-Zip, packed three times as fast.
12. **Four speeds**: `fast` (packs and unpacks in a blink, bigger files), `default` (beats 7-Zip's normal
   setting on size, time and memory), `max` (the same against 7-Zip's strongest setting), `ultra` (smallest
   of all for text: uses **PPMd**, which predicts the next letter from the previous ones like phone
   autocomplete; slow to unpack and hungry for memory, because the unpacker must rebuild the same model).

## Security

Done: password encryption (AES-256-GCM, key from Argon2id) that hides contents *and* file names and detects
any tampering; blocks `../` and absolute paths; never writes through symlinks; strips setuid/setgid; validates
every offset; BLAKE3 fingerprint per file; decoder memory capped; fuzz-tested with thousands of broken archives.

Like a locked diary: without the password the archive is unreadable noise, and if anyone changes even one
letter, E8 notices and refuses to open it.

Repair data (`-r 5`): like a spare-parts kit glued to the box. We cut the archive into ~4000 pieces,
write down a fingerprint of each, and add 5% extra "math pieces" (Reed-Solomon). If a scratch or bad disk
ruins some pieces, the fingerprints show exactly which ones, and the math pieces rebuild them, as long as
no more than 5% is ruined. RAR has this too; zip and 7z don't.

Missing: no external audit. Without a password, checksums catch accidents but
not deliberate edits.

## Other formats

E8 can open zip, tar (plain or .gz/.xz/.zst/.bz2) and 7z files, and can make zip, tar and 7z files. It
looks inside the file to see what it is, so a wrong file name doesn't fool it. It doesn't open RAR: the only
program that unpacks RAR is not open source, and everything in E8 is.

Every format goes through the same safety guard as our own archives, so a booby-trapped zip can't write outside
the folder you chose.

The 7z files E8 makes are smaller than the ones 7-Zip makes itself, and 7-Zip opens them like any other 7z.
The trick is the same as in our own format: sort files by kind, use the tuned LZMA2 settings with the right
filter for programs, and in `ultra` give text to PPMd and put files that are near-copies of each other in a
separate chunk, because the two engines are each good at one of those and bad at the other. (The long-range
pass is ours alone: the 7z format has no place for it.) Big folders are cut into the same 128 MiB pieces
7-Zip would cut them into, several pieces are packed at once, and 7-Zip unpacks them several at a time too.
Making such a file takes E8 less time and less memory than it takes 7-Zip.

## Time and memory (115 MB HTML docs, measured)

| tool | size | pack | pack memory | unpack | unpack memory |
|---|---|---|---|---|---|
| 7z default | 3.11 MB | 4.3 s | 385 MB | 0.30 s | 123 MB |
| E8 default | 2.77 MB | 2.6 s | 222 MB | 0.17 s | 122 MB |
| 7z -mx9 | 2.67 MB | 7.6 s | 1,180 MB | 0.27 s | 122 MB |
| E8 max | 2.52 MB | 5.3 s | 420 MB | 0.17 s | 121 MB |
| E8 ultra | 2.07 MB | 3.3 s | 1,494 MB | 3.0 s | 1,146 MB |

`default` and `max` are ahead of 7-Zip in every column. `ultra` shows what PPMd costs: the unpacker must
rebuild the same model, so it needs the same memory and time as packing. That is why it is its own mode.
