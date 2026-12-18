# How an app drives `e8`

The Mac app (and later the Linux one) does not link the engine: it ships the `e8`
program inside the app and runs it, one process per job. With `--json` the program
writes one JSON object per line on stdout. Messages for people go to stderr: show them
or ignore them, but don't parse them.

```
e8 --json <command> ...
```

`--json` works with every command. In this mode `e8` never asks for anything: a
password is passed with `--password-stdin` (the first line of stdin, read only if the
archive turns out to need one, so the flag can always be given), and without one
an encrypted archive fails with `password_needed`.

## Lines

Every line has an `event`. Fields may be added in later versions, so ignore the ones you
don't know.

| event | when | fields |
|---|---|---|
| `start` | first line | `op`: `create`, `extract`, `list`, `test`, `repair`, `protect` |
| `progress` | while working, at most 10 a second | `done`, `total` (bytes; `total` 0 = not known) |
| `entry` | `list`: one per entry, in archive order | `path`, `kind` (`file`, `dir`, `symlink`, `hardlink`), `size`, `mode`, `mtime` (Unix seconds), `link` (symlinks, hard links), `exact`: false when the name is not UTF-8 and shown with U+FFFD |
| `listed` | `list`: after the entries | `entries`, `bytes` (unpacked), `packed` |
| `done` | last line on success; exit status 0 | `op`, `seconds` and the fields below |
| `error` | last line on failure; exit status 1 | `op`, `code`, `message`, `repairable` |

`done` fields by command:

- `create`: `files`, `dirs`, `symlinks`, `duplicates` (.e8 only), `bytes`, `packed`, `repair_bytes` (.e8 only)
- `extract`: `files`, `bytes`, `skipped`
- `test`: `files`, `bytes`
- `list`: none (see `listed`)
- `repair`: `damaged_shards`, `damaged_parity`, `repairable`, `repaired`. With
  `--check`, damage is a result, not an error: `done` with `repairable`.
- `protect`: `repair_bytes`, `rebuilds_bytes`

For the progress ring use `done / total`. When `total` is 0 (extracting tar, or a
single gzip/xz file; creating zip, tar or 7z), `done` still counts bytes, but nothing
knows the end: show the ring as busy. A `.e8` archive counts what it packs, and when
extracting only the blocks that hold the chosen files, so the ring is right in both.

## Error codes

| code | show |
|---|---|
| `password_needed` | Unlock: ask for the password, run again with `--password-stdin` |
| `wrong_password` | Unlock with "Wrong password". (zip and 7z cannot always tell a wrong password from damage.) |
| `damaged` | Damaged. With `repairable: true` the archive carries repair data: offer Repair (`e8 --json repair <archive>`) |
| `not_archive` | Not an archive E8 can open |
| `not_found` | The archive (or a file to pack) is gone |
| `not_in_archive` | An `--only` path is not in the archive (the tree is out of date: list again) |
| `no_space` | Not enough space |
| `no_permission` | Can't save here |
| `failed` | Anything else, while packing: show `message` |

## Stopping a run

Send `SIGTERM` (`Process.terminate()` in Swift). `e8` removes what it had not finished:
a half-written archive is never left, the archive being replaced stays as it was, and
files not yet complete are removed (files already complete stay). The process then ends
by that signal, with no `done` or `error` line. `SIGKILL` cannot be cleaned up after:
don't use it.

## Extracting chosen files

```
e8 --json extract <archive> -C <folder> [--only <path>]... [--existing replace|keep-both|skip]
```

- `--only` takes a `path` as an `entry` gave it: a file, or a folder for everything under
  it. Repeat it for each ticked row of the tree. Without it (or with `.`), everything
  is extracted. A path that is in no entry fails the run with `not_in_archive`.
- `--existing` decides what happens when a file or link is already where one from the
  archive goes (the Replace / Keep both / Skip control):
  - `replace` (default): the archive's file takes its place.
  - `keep-both`: the archive's file gets the next free name next to it: `notes 2.txt`,
    `notes 3.txt`.
  - `skip`: what is there stays, and the archive's file is left out (counted in
    `skipped`).
  - Folders are always merged.
  - A tar hard link whose file is left out (not chosen, or skipped) is left out too.
- An `.e8` archive decodes only the blocks that hold chosen files.

## Passwords

```
printf '%s\n' "$password" | e8 --json --password-stdin extract a.e8 -C out
```

Write the password and a newline to the process's stdin, then close it. Never put it on
the command line: other programs can read it there. `E8_PASSWORD` in the environment
works too, but stdin is better. To create an encrypted archive add `-p` to `create`; the
password is not asked twice in JSON mode, so the app must have the user confirm it.

## A run, start to end

```
$ e8 --json extract photos.e8 -C ~/Downloads --only trip/day1
{"event":"start","op":"extract"}
{"event":"progress","done":1048576,"total":52428800}
...
{"event":"progress","done":52428800,"total":52428800}
{"event":"done","op":"extract","files":212,"bytes":52113920,"skipped":0,"seconds":0.412}
```

```
$ e8 --json list secret.e8
{"event":"start","op":"list"}
{"event":"error","op":"list","code":"password_needed","message":"archive is encrypted: a password is required","repairable":false}
```

## In Swift

Use `Process` with `executableURL` set to the `e8` inside the app bundle
(`Contents/Helpers/e8`, signed with the app, which works in the App Store sandbox). Read
`standardOutput` a line at a time and decode each line as JSON. Run a job on a
background task and update the window on the main actor. To stop, call `terminate()`.
