# Speed: as close to the filesystem below as FUSE allows

## What was measured

On a Galaxy S20 FE, files in memory, so that only the cost of the layer shows.

1. A program and squeezefs take turns waiting for each other. Both look half
   idle, so the scheduler keeps them on small processors at a low clock.
2. The kernel gives requests to waiting threads in turn. With 8 threads each
   looks idle: reads take three times as long as with one.
3. Before each `write` the kernel asks for `security.capability`: two round
   trips instead of one.
4. Names and attributes were asked for again after one second.

One thread alone is no answer: 8 programs that read from a cold disk then wait
for each other (250 instead of 31 µs per read).

## Design

**One thread takes the requests, helpers do what can wait.** Work runs at once
in the thread that took the request, in *quick* mode. In this mode the engine
fails with `WouldBlock`, before it has changed anything, if it would have to
unpack a file, wait for the lock of a file, or read data that is not in memory
(`RWF_NOWAIT`). The same work is then given to a helper. Work that cannot tell
beforehand (metadata, writes, filesystems without `RWF_NOWAIT`) is timed: once
it was slow, the next work of its kind goes to helpers for 50 ms.
`fsync`, copying and compressing on demand always go to helpers. The helper
that became idle last is used first, so few of them stay busy instead of all
being half idle.

**Waiting for the next request without sleeping.** While requests follow each
other quickly, the thread asks again and again instead of sleeping: up to
200 µs, plus 4 ms per MiB of the last request, because the program needs time
to prepare as much again. That saves the wake-up, and shows the scheduler that
there is work to do. Single requests never start it. fuser repeats a read that
says `EAGAIN`, so this is `O_NONBLOCK` on the device, set by the first request
of a series and cleared by a small watching thread. Not with fewer than 4
processors. `--no-busy-wait` turns it off.

**The kernel moves the data of plain files itself** (FUSE passthrough), if we
may: as root, or if the program file has the capability `cap_sys_admin` as
*permitted* (`setcap cap_sys_admin+p`). It is made effective only around the one
system call that needs it.

- All opens of a file must be of the same kind while one is left. The first one
  decides: plain files are direct, compressed ones are not.
- A file that is open directly is never swapped. If it was opened while being
  compressed, the result is thrown away.
- A written file that looks like one of ours is wrapped when the last handle
  closes, not the last one that writes.
- The kernel does not tell us about direct writes, so as root we could not clear
  the set-user-ID bit. As root, files that others can write, or that have such
  a bit, are not direct.

**Fewer requests.** Names, missing names and attributes are remembered for 60 s,
because only we change them; 1 s and no missing names where `a` and `A` are the
same. The kernel is told when a file was swapped. Folders are listed together
with attributes, and lists are cached. `FUSE_HANDLE_KILLPRIV_V2` saves the
question before each write; we clear the bits instead. No `FLUSH` where closing
cannot fail (local filesystems).

**Copying inside the mount** (`copy_file_range`, which `cp` uses) is done below,
so btrfs and xfs share the data.

**Compressed files** are unpacked ahead by several helpers when read in order.

**`--write-cache`** (off): programs write into memory and the data follows
later. Fast without any privileges, but a full disk is reported by `close` and
`fsync` only, which many programs ignore. That is why it is off.

## Not done

FUSE over io_uring: the library does not support it, and the kernel needs a
module option. Choosing processors by hand: wrong on other machines.
