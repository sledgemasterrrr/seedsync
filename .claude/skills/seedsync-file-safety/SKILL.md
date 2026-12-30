---
name: seedsync-file-safety
description: The rules that keep user files safe in SeedSync, with the lftp and file system traps already found. Read before changing or reviewing downloads, resume, partial files, checksums, swaps, extraction, or local or seedbox deletes.
---
# File safety in SeedSync

Every rule here exists because breaking it damaged or lost a file in a test.

## Rules

1. **Prove ownership or keep the file.** A matching name, size or date is no
   proof. Only a file SeedSync surely made may be written to or deleted.
2. **Download aside.** (PR 14) Downloads are written in `.seedsync-fetch`.
   Nothing in the download folder is claimed or written while one runs.
3. **Check, then publish.** Compare SHA-256 with the seedbox. A copy that can't
   be checked is "Not checked": usable, never extracted automatically, and never
   the reason to replace or delete something else.
4. **Never rename over a file.** Move from a saved and synced list. If a step
   fails, stop, keep everything and say where it is. The next try goes forward
   from the list. No undo.
5. **Decide what may be replaced when the list is made.** A file that arrives or
   changes later stays.
6. **Let go of old copies last**: after every new file is in place, synced and
   hashed again, and the old one is unchanged.
7. **Seedbox delete**: list fresh, check every file, list again, delete only those
   files. If anything changed, refuse.
8. **Extraction** unpacks into its own hidden folder and moves files in at the
   end. Links that lead outside are left out.
9. **Record progress only after the data is flushed**, and remember every flush
   error. Linux reports a lost write once per open file.
10. **Retries end.** The count survives a restart, then the user sees a problem
    with fix steps.
11. **Back up the database before a schema change.** No backup, no upgrade.

## lftp traps (4.9.3)

- `pget -c` without a status file trusts the file's length. Fresh downloads run
  without `-c`.
- `pget:save-status 1s` together with `-c` can forget finished parts. Use it for
  fresh starts only.
- `pget -n 1` and `mirror --use-pget-n=1` ignore the status file and leave gaps.
  With a status file present, use at least 2 connections.
- A fresh `pget` reserves the full length, so length and disk use aren't progress.
- `net:connection-limit` does nothing. `mirror --dereference` can loop forever.

## File system traps

- Unraid user shares, SMB and NFS can change device and inode numbers.
- Some file systems lack hard links, holes or rename-without-replace. Handle each.
- A share can ignore upper and lower case. Ask the file system, don't guess.

## Questions to answer for any change here

What happens on: stop, hard kill at each step, restart, full disk, write error,
the user editing or adding a file meanwhile, the seedbox file changing, both
engines, temporary names on and off, folders, and a half-finished download from
1.0.0 or 1.1.0?
