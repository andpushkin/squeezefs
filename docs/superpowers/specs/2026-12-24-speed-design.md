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
beforehand (metadata, writes, filesystems without `RWF_NOWAIT`) is timed: when
it was slow twice within 50 ms, the next work of its kind goes to helpers for
50 ms. Once can be a coincidence, and a helper makes a quick request five times
as slow. Reading a folder is a kind of its own, because it looks up many files.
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
- A program can close a file and still have it mapped into memory. The kernel
  does not tell us that. So before a swap we ask for a lease (`F_SETLEASE`) on
  the file below, which is refused if anybody else has it open or mapped. That
  also finds programs that opened it before we were mounted over it. A file in
  use is tried again later. No direct access where there are no leases, for files
  of other owners, or over overlay and other layers, which hide mappings.
- Writing through mapped memory changes the time of a file without the kernel
  noticing, so files changed within the last minute are remembered for 1 s only.
- Files up to 128 KiB that are opened only to be read are not direct: the
  preparation takes longer than it saves.
- A written file that looks like one of ours is wrapped when the last handle
  closes, not the last one that writes.
- The kernel does not tell us about direct writes, so we cannot clear the
  set-user-ID bit then. The filesystem below does it, unless the one who handed
  over the file has the right `CAP_FSETID`. So root gives that up for this call.
  Files that have such a bit are not direct, and the kernel must not remember
  their attributes, because they can get it while they are open. (Before, files
  that others can write were not direct as root. But on Ubuntu and Fedora all
  files of normal users are like that, for their group.)

**Fewer requests.** Names, missing names and attributes are remembered for 60 s,
because only we change them; 1 s and no missing names where `a` and `A` are the
same. The kernel is told when a file was swapped. Folders are listed together
with attributes, and lists are cached. `FUSE_HANDLE_KILLPRIV_V2` saves the
question before each write; we clear the bits instead. No `FLUSH` where closing
cannot fail (local filesystems).

**Lists that say whether they are complete.** To show the size of a file we must
know whether it is compressed. Before, each file that was not on a list was
opened, which is one read from the disk per file. Now the last line of the list
`compressed` can say that all other files in the folder are plain.

- Before a compressed file gets a name in a folder (by compressing, wrapping or
  renaming) the saved list is deleted and that is synced. It is written again
  with the next saving, but never as complete while such a file is on its way.
- Without a list, after a crash, or with one from an older version, the files
  themselves are looked at, as before. The worker does that for whole folders
  when there is time, and then saves a complete list.
- When a file is opened its header is checked in any case. If somebody put a
  compressed file into a folder from outside, only its size is wrong until then.
  `--recheck` avoids that too.

**Copying inside the mount** (`copy_file_range`, which `cp` uses) is done below,
so btrfs and xfs share the data.

**Compressed files** are unpacked ahead by several helpers when read in order.

**All processors** compress, compare and unpack. A thread takes the next 128 KiB
piece as soon as it is done with one, so slow processors get less. Pieces are
written in order. A thread is only added if there are 4 pieces for it, or 8 to
unpack: with less, starting it took longer than it saved. Many small files are shared
out one by one. There are two crews: one for the queue, one for what somebody
waits for (`squeezefs compress`, opening a compressed file to change it).

**Out of the way.** Lowest priority is not enough. While 4 of 8 processors were
compressing, another program with one thread sometimes took 170 ms for what else
took 60, though 4 processors were free. Probably the scheduler had put it on a
slow one and left it there. `SCHED_IDLE` for the helpers did not avoid that. With 2
threads it never happened. So the crew for the queue gets all processors only
while others use less than half of one, and otherwise a quarter. It looks every
200 ms, and threads leave after the piece they work on. Then: 59 to 61 ms in 10 of
10 tries. (Alone it takes 50 ms; one thread in the background costs the same.)

220 MB in memory, in seconds, with one thread and level 9 as it was before, and now:

| | before | now |
|---|---|---|
| `squeezefs compress`, one large file | 4.7 | 0.8 |
| The same, many files | 1.9 | 1.1 |
| One large file in the background, from the first byte written | 5.2 | 1.3 |
| Many files in the background | 5.2 | 1.6 |
| `squeezefs decompress`, many files | 0.57 | 0.22 |

**Level 5.** 453 MB of programs and source, all processors together:

| Level | Processor time | Stored |
|---|---|---|
| 9 | 24 s | 160 MB |
| 6 | 16.5 s | 161 MB |
| 5 | 13.9 s | 164 MB |
| 3 | 11.7 s | 170 MB |
| 1 | 6.5 s | 176 MB |

**`--write-cache`** (off): programs write into memory and the data follows
later. Fast without any privileges, but a full disk is reported by `close` and
`fsync` only, which many programs ignore. That is why it is off.

## Result

Galaxy S20 FE. In memory, so that only the cost of the layer shows:

| | without | first version | now | now, direct |
|---|---|---|---|---|
| Write, 1 MiB pieces | 1550 MB/s | 167 | 540-640 | 1520 |
| Write, 4 KiB pieces | 840 MB/s | 12 | 70-150 | 880 |
| Read | 3780 MB/s | 720 | 1350 | 3570 |
| Read, compressed | | 120 | 890 | 890 |
| Read 4 KiB anywhere | 6 µs | 86 | 31 | 5 |
| Create a file of 4 KiB | 17 µs | 670 | 210 | 240 |
| Open and read a file of 4 KiB | 21 µs | 590 | 150 | 160 |

7900 source files on btrfs, in seconds (numbers vary by about a third):

| | without | first version | now | now, direct |
|---|---|---|---|---|
| Copy into it (without reflink) | 3.0 | 9.5 | 2.0 | 2.9 |
| `ls -lR`, first time | 0.2 | 4.9 | 1.0 | 1.2 |
| `grep -r` | 0.2 | 11.5 | 0.9 | 1.2 |
| Read with 8 programs | 0.2 | 0.7 | 0.7 | 0.8 |
| Delete | 1.2 | 12.0 | 2.1 | 3.0 |

Compiling squeezefs in it: 74 s, 72 s direct, 70 s without. Compiling again after
a small change: 4.6 s, 2.8 s direct, 1.8 s without. Without busy waiting the
first takes 79 s, so it helps even when all processors are busy.

What is left is the price of a round trip, about 30 µs. A small file needs three
to be read (open, read, close) and five to be created (look up, create, ask for
`security.capability`, write, close). The work of the daemon is the smaller part.

## Tried and dropped

- Giving the kernel the content of small files when they are opened
  (`FUSE_NOTIFY_STORE`): one request less, but not faster. The copy costs the same.
- Program and daemon on the same processor: 27 instead of 33 µs for a round trip,
  but we cannot keep a program on a processor.
- Extended attributes with `getxattrat` instead of `/proc/self/fd`: saves 1 µs.

## Not done

FUSE over io_uring: the library does not support it, and the kernel needs a
module option. Choosing processors by hand: wrong on other machines.
