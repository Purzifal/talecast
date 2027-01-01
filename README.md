# Talecast

Plays your audiobooks, and reads your other books aloud in your own voices. It shows the text
and highlights each word as it is spoken. It all runs on your computer, with no account, and works offline once it is set up.
Your books and voices are never sent over the internet.

## What you need

- Windows 10 or 11, 64-bit. Linux is not ready yet.
- About 6 GB of free space, or 11 GB with trained voices.
- For trained voices, an NVIDIA graphics card with about 6 GB of free memory. Playing audiobooks works without one.
- For reading aloud, a trained voice. None are included. They are `.safetensors` files made for Talecast, using VoxCPM2.

## The first time

1. Download the zip from [Releases](https://github.com/Purzifal/talecast/releases).
2. Unpack it where you want to keep it. Your books and voices will be in the same folder.
3. Open `Talecast.exe`. Windows may warn you that it does not know the program, because it is not signed.

A setup screen shows the folder it uses and what it needs to download, and waits for
you to choose **Download**:

- **Audiobooks and moving text**, 2.5 GB. This is always needed.
- **Trained voices**, 5 GB more. This is optional, and needs an NVIDIA graphics card.

Before you choose, you can see every file, what it is for, where
it comes from and its licence. The same list is in [downloads.json](downloads.json). Each file is
checked before it is used, and a record is kept in `downloads.log`. Most parts are open source, but the
ones from NVIDIA and Microsoft are not. Parts that Talecast never uses are left out when unpacking.
If you skipped the voices, you can add them in **Settings**. Once this is done, the setup screen is not shown again.

## How to use it

1. Open `Talecast.exe`.
2. Drop audiobooks, ebooks and trained voices into `Inbox`. They are renamed and sorted for you.
   If an audiobook has many files, keep them together in a folder.
3. Choose the book and press **Start** or **Continue**.

Books are filed as `Author / Series / 01 - Title`, using the details inside the files. An audiobook
and its ebook are put together, even if the name of the ebook is untidy. If something is unclear, or you already
have that ebook, it stays in `Inbox` and the Settings button shows a number. Settings then asks you about it. Nothing
is overwritten, and you can undo it there.

If you add an audiobook you already have, Talecast keeps the one with the higher bit rate, and puts the other in the
Recycle Bin. The same book read by someone else is kept as a separate book, and both use the same ebook. If Talecast
is not sure, such as when the title or reader is written differently, it asks you to keep both or the better one.

You can also put books straight into `Books` yourself. Those are never moved or renamed.

Each audiobook's text is synced to the recording, one book at a time. A 13 hour book takes about a minute, and it is
only done once. Books without a file in `Synced` are found when Talecast opens and synced by themselves, including any
you put straight into `Books`. A book you open goes next, and you can listen while you wait.

While books are syncing, the library shows a bar in two halves. The green half on top is the book being synced, and the
orange half below is all of them. If you close Talecast, it does the remaining books the next time you open it.

Your place in every book is saved for you.

The library shows the cover, narrator, series and other details found inside your files. If a
book has no cover, put a picture named `cover.jpg` in its folder.

Sort the library by when you last listened, when you added it, title or author. **Collections** shows each series together
under its name. If you have the same book read by two people, each reader gets a collection, such as "The Saga (Jane Doe)".
On a PC, **Covers** changes the size of the covers.

Headphones mean there is a recording, and an open book means there is text.

| To do this | Do this |
| --- | --- |
| Go to another part | Click any word, or use the chapter list or slider |
| Change the volume | Use the slider at the bottom, the up and down arrow keys, or the mouse wheel over it. **M** mutes |
| Change who is reading | Use the button at the bottom left. You can switch between the audiobook and any voice |
| Change the speed | Use the button next to it (audiobooks only) |
| Read along on a whole page | Choose **Full page**. The left and right arrow keys turn the page |
| Play or pause | Space bar |
| Go back to the library | Escape. The book keeps playing |

## Missing details

If a book does not say everything about itself, choose it, then **About**, then **Look up missing details**. Books
waiting in **Settings** have the same button. You see what was found before anything is kept. It only fills in what is
missing, and never changes your files.

- **Audiobooks** use [Audnexus](https://audnex.us), run by volunteers. Only the ASIN is sent, which is the number Audible
  gives a book. If your file does not have it, paste a link to the book on Audible. Covers come from Amazon.
- **Ebooks** use [Open Library](https://openlibrary.org), run by the Internet Archive. Only the title and author are sent.

Talecast goes online only for this, when you press the button, for the downloads above, and for [updates](#updates). Each
time is noted in `downloads.log`.

## Updates

Talecast can tell you when there is a new version. It is off until you turn it on in **Settings**, and nothing is
downloaded or changed until you press **Update**.

- **Check for updates automatically** asks GitHub for the latest version, once a day. If that fails, it tries again. **Check for updates now** asks
  once. GitHub can see your IP address, as any website can. Nothing about you or your books is sent.
- When there is a new version, a message opens and shows what is new. **Update** downloads it, checks that it is complete and signed by the
  developer, and installs it when Talecast restarts. If anything goes wrong, the old files are put back.
- **Not now** asks again at the next check. **Skip this version** waits for a newer one.

Your books, voices, settings and places are kept. A copy that holds the source code is updated with Git instead.

## Phones, tablets and other computers

Choose **Settings**, **Phones and tablets**, then **Turn on**. Windows may ask whether to allow Talecast on your
network. Point the camera of your phone or tablet at the picture, or type in the address and the code.

- It is off until you turn it on, and works only on your own network. Nothing goes over the internet.
- Every device needs the code. **New code** disconnects them all. The connection is not encrypted, so only
  use it on a network you trust.
- Other devices can listen and read. They cannot change settings, sort files or download anything.
- Your place in each book is shared.
- Keep Talecast open on the PC. It can be minimised or in the system tray, but the PC must be awake.

## Keeping it in the system tray

Closing the window normally closes Talecast. To keep it running beside the clock instead, turn on **Keep
Talecast in the system tray** in **Settings**. The window is then unloaded, which frees its memory. A book that is
playing carries on, and the media keys still work. The window is unloaded once it
has been paused for five minutes. Click the icon to open the window again, or
right-click it and choose **Quit**.

## On a Xeneon Edge

There is a separate [widget for the Corsair Xeneon Edge](https://github.com/Purzifal/talecast-xeneon-edge). It shows what Talecast is playing, with the moving
words, and has the library and every control. The sound still comes from Talecast, so Talecast must be open
or in the system tray. Only programs on this PC can connect, and websites are refused.

## On a Stream Deck

There is a separate [plugin for the Stream Deck](https://github.com/Purzifal/talecast-stream-deck). Its keys play, pause, skip, and change the chapter, volume, speed
and reader. On a Stream Deck + the dials do too. It only talks to Talecast on the same PC.

## Which files work

- **Recordings:** M4B, M4A, MP3, FLAC, OGG, OPUS and WAV. A book can be one file or many. Many
  files are played in the order of their names.
- **Text:** EPUB and plain text (`.txt`). The text is optional.

Copy-protected files cannot be opened, such as AAX files from Audible. Talecast does not remove
protection.

## Good to know

- The recording and the text should be the same version of the book. Parts that are not read
  aloud, such as the contents page, are left unhighlighted.
- Syncing works for books in English.
- Everything Talecast needs is in its folder, so you can move it anywhere. Close it first.
- Voices need an NVIDIA graphics card. Playing an audiobook does not.
- A voice uses about 6 GB of graphics card memory, but only while it is being used. It loads when you
  press play, which takes a few seconds, and unloads a few seconds after you pause or stop.
- If a voice says a word wrong, add a line such as
  `Siobhan = shiv-awn` to a file named `Pronunciations.txt` in this folder.

## Building it yourself

Install [Rust](https://rustup.rs), then run `powershell -ExecutionPolicy Bypass -File build.ps1`. The
release is put in `dist`, in a folder named after its version, as a zip. Unpack it to use it.

`release.ps1` does the same and signs it, which needs the private release key. Without that key, your own builds work, but
installed copies do not accept them as updates.

Add `-Full` to `build.ps1` to include the engine and models, so that it works straight away. That makes about 8 GB.

Linux should work, but has not been tried. It opens in your web browser there instead of its own window, and
cannot download its parts yet.

## Licence

Free for everyone, with public source code, and never for sale. You may use, change and share it, at home or at work, if
you never charge for it, keep the source public under the same licence, and link back here. See the [licence](LICENSE).
Versions up to 0.2.1 were released under the GPL 3.0.

The licence covers only the Talecast code. The models and other parts made by others keep their own licences, which are
listed in [downloads.json](downloads.json). Talecast uses
[VoxCPM2](https://github.com/OpenBMB/VoxCPM), a shortened copy of which is in `engine/voxcpm-src`, and
[wav2vec2-base-960h](https://huggingface.co/facebook/wav2vec2-base-960h). Both are under Apache 2.0.
