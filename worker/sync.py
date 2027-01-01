"""Looks inside audiobooks, and finds when each word of a book is spoken.

  sync.py info  <request>    {"books": [{"files": [...], "text": ..., "picture": ..., "cover": ...}, ...]}
  sync.py match <request>    {"files": [...], "lengths": [...], "passages": [...]}

The request is a JSON file. Replies are printed as lines of JSON.

How matching works:
  1. A small speech model listens to the recording and writes down roughly what it hears.
  2. Phrases that appear in both the recording and the book pin the two together.
  3. Between the pins, each letter of the book is fitted to the sound.

Based on wav2vec2-base-960h (Apache 2.0).
"""

import html
import io
import json
import posixpath
import queue
import re
import sys
import threading
import traceback
import unicodedata
import zipfile
from bisect import bisect_left
from collections import Counter
from fractions import Fraction
from pathlib import Path
from urllib.parse import unquote
from xml.etree import ElementTree

ROOT = Path(__file__).resolve().parent.parent

import av
import numpy as np

import words

RATE = 16000
STEP = 320  # samples in one step of the speech model, which is a fiftieth of a second
CORE, EDGE = 20, 1  # seconds heard at a time, and extra on each side for context
BLANK, SPACE = 0, 4
HEARD = 0.9  # how much of the work is done when everything has been heard


def send(event, **details):
    print(json.dumps({"event": event, **details}), flush=True)


# ---------------------------------------------------------------- recordings


def seconds(container):
    sound = container.streams.audio[0]
    if container.format.name == "mp3":
        # The length written in an MP3 is often a guess, so add up every part.
        return float(sum(p.duration or 0 for p in container.demux(sound)) * sound.time_base)
    if sound.duration:
        return float(sound.duration * sound.time_base)
    return (container.duration or 0) / av.time_base


def plain(text):
    """Descriptions are often small web pages, so only the words are kept."""
    text = re.sub(r"<(br|/p|/div)[^>]*>", "\n", text or "", flags=re.I)
    text = html.unescape(re.sub(r"<[^>]+>", "", text))
    return re.sub(r"\s*\n\s*", "\n", re.sub(r"[ \t\xa0]+", " ", text)).strip()


def first(tags, *names):
    return next((plain(tags[n]) for n in names if plain(tags.get(n))), "")


def year(text):
    found = re.search(r"\b(1[0-9]|20)\d\d\b", text or "")
    return found[0] if found else ""


def recording_details(tags, single):
    about = [first(tags, n) for n in ("description", "synopsis", "longdesc", "comment")]
    about = [t for t in about if not re.fullmatch(r"\S*", t)]  # a lone web address says nothing
    # Audible sometimes puts an advert with a web address where the name of the book belongs.
    titles = [first(tags, "album"), first(tags, "title") if single else ""]
    title = next((t for t in titles if t and "://" not in t), "")
    details = {
        "title": re.sub(r"\s*[(\[]unabridged[)\]]", "", title, flags=re.I),
        "subtitle": first(tags, "subtitle"),
        "author": first(tags, "author", "album_artist", "artist"),
        "narrator": first(tags, "narrator", "narratedby", "composer", "performer"),
        "series": first(tags, "series", "mvnm"),
        "number": first(tags, "part", "series-part", "mvin"),
        "year": year(first(tags, "date", "year")),
        "genre": first(tags, "genre"),
        "publisher": first(tags, "publisher"),
        "description": max(about, key=len, default=""),
        "asin": first(tags, "audible_asin", "asin"),
        "region": first(tags, "audible_locale"),
    }
    if details["narrator"] == details["author"]:
        details["narrator"] = ""
    return details


def text_details(file):
    """What an EPUB says about itself, and its cover picture."""
    with zipfile.ZipFile(file) as book:
        container = ElementTree.fromstring(book.read("META-INF/container.xml"))
        package = next(e.get("full-path") for e in container.iter() if e.tag.endswith("rootfile"))
        root = ElementTree.fromstring(book.read(package))
        found, named, items, picture = {}, {}, {}, None
        for e in root.iter():
            tag = e.tag.split("}")[-1]
            if tag == "meta":
                named.setdefault(e.get("name") or e.get("property"), e.get("content") or e.text or "")
            elif tag == "item":
                items[e.get("id")] = e.get("href")
                if "cover-image" in (e.get("properties") or ""):
                    picture = e.get("href")
            elif e.text and e.text.strip():
                found.setdefault(tag, []).append(e.text.strip())
        picture = picture or items.get(named.get("cover"))
        cover = None
        if picture:
            path = posixpath.normpath(posixpath.join(posixpath.dirname(package), unquote(picture)))
            cover = book.read(path) if path in book.namelist() else None
    title, _, subtitle = found.get("title", [""])[0].partition(": ")
    return {
        "title": title,
        "subtitle": subtitle,
        "author": ", ".join(found.get("creator", [])[:3]),
        "series": named.get("calibre:series") or named.get("belongs-to-collection") or "",
        "number": named.get("calibre:series_index") or named.get("group-position") or "",
        "year": year(found.get("date", [""])[0]),
        "genre": ", ".join(s for s in found.get("subject", []) if "--" not in s)[:80],
        "publisher": found.get("publisher", [""])[0],
        "description": plain(found.get("description", [""])[0]),
    }, cover


def save_cover(data, path):
    """Saves a picture at a sensible size."""
    with av.open(io.BytesIO(data)) as source:
        picture = next(source.decode(video=0))
    scale = min(1, 600 / max(picture.width, picture.height))
    wide, high = (max(2, round(n * scale / 2) * 2) for n in (picture.width, picture.height))
    small = picture.reformat(wide, high, "yuvj420p", interpolation="LANCZOS")
    small.pts = 0
    encoder = av.CodecContext.create("mjpeg", "w")
    encoder.width, encoder.height, encoder.pix_fmt = wide, high, "yuvj420p"
    encoder.time_base = Fraction(1, 1)
    encoder.qmin = encoder.qmax = 3
    data = b"".join(bytes(p) for p in [*encoder.encode(small), *encoder.encode(None)])
    Path(path).write_bytes(data)


def info(files, text=None, picture=None, cover=None):
    details = {"files": [], "chapters": [], **recording_details({}, True)}
    pictures = [Path(picture).read_bytes] if picture else []
    total = 0
    for number, file in enumerate(files):
        with av.open(file) as container:
            if not container.streams.audio:
                raise ValueError("There is no sound in " + Path(file).name)
            tags = {k.lower(): v for k, v in {**container.streams.audio[0].metadata, **container.metadata}.items()}
            if number == 0:
                details |= recording_details(tags, len(files) == 1)
                for stream in container.streams.video:
                    if packet := next(container.demux(stream), None):
                        pictures.append(lambda data=bytes(packet): data)
                        break
                container.seek(0)
            inside = container.chapters() if len(files) == 1 else []
            length = seconds(container)
            for count, chapter in enumerate(inside):
                name = chapter["metadata"].get("title") or f"Chapter {count + 1}"
                details["chapters"].append({"title": name, "start": float(chapter["start"] * chapter["time_base"])})
            if not inside:
                details["chapters"].append({"title": tags.get("title") or Path(file).stem, "start": total})
        details["files"].append(length)
        total += length
    if not details["asin"] and (found := re.search(r"\bB0[A-Z0-9]{8}\b", " ".join(files[:1]))):
        details["asin"] = found[0]
    if text and text.lower().endswith(".epub"):
        try:
            more, inside = text_details(text)
            if details["title"]:
                more["subtitle"] = ""  # it may not belong with this title
            details |= {k: v for k, v in more.items() if v and not details[k]}
            if inside:
                pictures.append(lambda: inside)
        except Exception as error:
            print("No details from the text:", error, file=sys.stderr)
    for read in pictures if cover else []:
        try:
            save_cover(read(), cover)
            details["cover"] = Path(cover).name
            break
        except Exception as error:
            print("Unusable picture:", error, file=sys.stderr)
    return details


def listen(file):
    """The sound of a file as pieces of 16 kHz mono."""
    with av.open(file) as container:
        sound = container.streams.audio[0]
        sound.codec_context.thread_type = "AUTO"
        change = av.AudioResampler(format="flt", layout="mono", rate=RATE, frame_size=RATE * 5)
        for frame in container.decode(sound):
            for part in change.resample(frame):
                yield part.to_ndarray()[0]
        for part in change.resample(None):
            yield part.to_ndarray()[0]


def chunks(files):
    """Equal pieces that overlap at the edges, ready for the speech model."""
    core, edge = CORE * RATE, EDGE * RATE
    for number, file in enumerate(files):
        held = np.zeros(edge, np.float32)
        parts, size, begun = [held], edge, 0
        for part in listen(file):
            parts.append(part)
            size += len(part)
            while size >= core + 2 * edge:
                held = np.concatenate(parts)
                yield number, begun, held[: core + 2 * edge]
                begun += CORE
                held = held[core:]
                parts, size = [held], len(held)
        held = np.concatenate(parts)
        if len(held) > edge:
            yield number, begun, np.pad(held, (0, core + 2 * edge - len(held)))


def hear(files, lengths):
    """How likely each letter is at each moment of the whole recording."""
    import torch
    from transformers import Wav2Vec2ForCTC

    device = "cuda" if torch.cuda.is_available() else "cpu"
    kind = torch.float16 if device == "cuda" else torch.float32
    model = Wav2Vec2ForCTC.from_pretrained(ROOT / "models" / "wav2vec2", dtype=kind).to(device).eval()

    # The sound is prepared while the model is working, which saves time.
    waiting, stop = queue.Queue(64), object()

    def prepare():
        try:
            for chunk in chunks(files):
                waiting.put(chunk)
            waiting.put(stop)
        except Exception as error:
            waiting.put(error)

    threading.Thread(target=prepare, daemon=True).start()
    per, edge = CORE * RATE // STEP, EDGE * RATE // STEP
    letters, times = [], []
    before, total = np.concatenate([[0], np.cumsum(lengths)]), sum(lengths)
    batch, running = [], True
    while running:
        item = waiting.get()
        if isinstance(item, Exception):
            raise item
        running = item is not stop
        if running:
            batch.append(item)
        if not batch or (running and len(batch) < 16):
            continue
        sound = torch.from_numpy(np.stack([b[2] for b in batch])).to(device)
        sound = (sound - sound.mean(1, keepdim=True)) / (sound.std(1, keepdim=True) + 1e-5)
        with torch.inference_mode():
            found = model(sound.to(kind)).logits.float().log_softmax(-1)[:, edge : edge + per]
        found = found.half().cpu().numpy()
        for (number, begun, _), one in zip(batch, found):
            when = before[number] + begun + np.arange(per) * STEP / RATE + 0.0125
            keep = when < before[number + 1]
            letters.append(one[keep])
            times.append(when[keep])
        send("progress", done=HEARD * (float(min(1, times[-1][-1] / total)) if len(times[-1]) else 1))
        batch = []
    return np.concatenate(letters), np.concatenate(times)


def heard_words(letters, names):
    """The words the model believes it heard, and the step where each begins."""
    best = letters.argmax(1)
    changed = np.flatnonzero(np.diff(best, prepend=-1))
    words, starts, current, begun = [], [], "", 0
    for step in changed:
        letter = best[step]
        if letter == SPACE:
            if current:
                words.append(current)
                starts.append(begun)
            current = ""
        elif letter > SPACE:
            if not current:
                begun = int(step)
            current += names[letter]
    if current:
        words.append(current)
        starts.append(begun)
    return words, starts


# ------------------------------------------------------------------ matching


def spoken(word):
    """The letters that are heard when a printed word is read aloud."""
    if any(c.isdigit() for c in word):
        word = words.ready(word)
    word = unicodedata.normalize("NFKD", word.replace("&", " and ").replace("’", "'")).upper()
    word = "".join(c for c in word if not unicodedata.combining(c))
    return [w.strip("'") for w in re.findall(r"[A-Z']+", word) if w.strip("'")]


def rising(pairs):
    """The longest run of pairs that move forward in both the book and the recording."""
    tails, ends, back = [], [], []
    for index, (_, b) in enumerate(pairs):
        at = bisect_left(tails, b)
        tails[at : at + 1] = [b]
        ends[at : at + 1] = [index]
        back.append(ends[at - 1] if at else -1)
    path, index = [], ends[-1] if ends else -1
    while index >= 0:
        path.append(pairs[index])
        index = back[index]
    return path[::-1]


# Longer phrases are matched first. Shorter ones are only trusted in small gaps.
SIZES = [(6, 1e9), (4, 20000), (3, 2000), (2, 200), (1, 25)]


def pin(book, heard):
    """Pairs of (word in the book, word in the recording) that are the same."""
    pairs, work = [], [(0, len(book), 0, len(heard), 0)]
    while work:
        a0, a1, b0, b1, level = work.pop()
        if level == len(SIZES) or a1 <= a0 or b1 <= b0:
            continue
        size, most = SIZES[level]
        if max(a1 - a0, b1 - b0) > most:
            continue

        def phrases(words, start, end):
            found = [tuple(words[i : i + size]) for i in range(start, end - size + 1)]
            count = Counter(found)
            return {p: start + i for i, p in enumerate(found) if count[p] == 1}

        ours, theirs = phrases(book, a0, a1), phrases(heard, b0, b1)
        same = rising(sorted((a, theirs[p]) for p, a in ours.items() if p in theirs))
        same = sorted({(a + i, b + i) for a, b in same for i in range(size)})
        same = rising([p for i, p in enumerate(same) if not i or same[i - 1][0] < p[0]])
        pairs += same
        edges = [(a0 - 1, b0 - 1), *same, (a1, b1)]
        for (a, b), (c, d) in zip(edges, edges[1:]):
            work.append((a + 1, c, b + 1, d, level + 1))
    return sorted(pairs)


def fit(jobs, letters, codes):
    """Finds the step where each word begins. Each job is a run of words and a run of steps."""
    results = {}
    jobs = sorted(jobs, key=lambda j: j[3] - j[2])
    total = len(jobs)
    while jobs:
        send("progress", done=HEARD + (1 - HEARD) * (1 - len(jobs) / total))
        # Jobs of similar length are done together, within a sensible amount of memory.
        steps = jobs[-1][3] - jobs[-1][2]
        count, widest = 0, 0
        for job in reversed(jobs[-128:]):
            widest = max(widest, 2 * sum(len(codes[w]) for w in range(job[0], job[1])) + 1)
            if count and steps * widest * (count + 1) > 150_000_000:
                break
            count += 1
        group, jobs = jobs[-count:], jobs[:-count]

        # Every letter has a place, with a gap before and after it. Gaps between words
        # can also hold sounds that are not in the book.
        states = [[c for w in range(j[0], j[1]) for c in codes[w]] for j in group]
        width = max(2 * len(s) + 1 for s in states)
        letter = np.zeros((count, width), np.int64)
        between, valid = np.zeros((count, width), bool), np.zeros((count, width), bool)
        skip, first = np.zeros((count, width), bool), []
        for row, (job, codes_in) in enumerate(zip(group, states)):
            letter[row, 1 : 2 * len(codes_in) : 2] = codes_in
            valid[row, : 2 * len(codes_in) + 1] = True
            at, places = 0, []
            for w in range(job[0], job[1]):
                between[row, 2 * at] = True
                places.append(2 * at + 1)
                at += len(codes[w])
            between[row, 2 * at] = True
            first.append(places)
            for i in range(1, len(codes_in)):
                skip[row, 2 * i + 1] = codes_in[i] != codes_in[i - 1]

        rows = np.arange(count)
        never = -1e9
        score = np.full((count, width), never, np.float32)
        score[:, 0] = 0
        came = np.zeros((steps, count, width), np.uint8)
        sizes = np.array([j[3] - j[2] for j in group])
        begins = np.array([j[2] for j in group])
        final = np.zeros((count, width), np.float32)
        for step in range(steps):
            now = letters[np.minimum(begins + step, len(letters) - 1)].astype(np.float32)
            likely = now[rows[:, None], letter]
            other = np.maximum(np.maximum(now[:, BLANK], now[:, SPACE]), now.max(1) - 2.0)
            likely = np.where(between, other[:, None], likely)
            one = np.full_like(score, never)
            one[:, 1:] = score[:, :-1]
            two = np.full_like(score, never)
            two[:, 2:] = np.where(skip[:, 2:], score[:, :-2], never)
            best = np.maximum(np.maximum(score, one), two)
            came[step] = np.where(best == score, 0, np.where(best == one, 1, 2))
            score = np.where(valid, best + likely, never)
            for row in np.flatnonzero(sizes == step + 1):
                final[row] = score[row]
        for row, job in enumerate(group):
            last = 2 * len(states[row])
            at = last if final[row, last] >= final[row, last - 1] else last - 1
            begin = np.zeros(width, np.int64)
            for step in range(sizes[row] - 1, -1, -1):
                begin[at] = step
                at -= int(came[step, row, at])
            for w, place in zip(range(job[0], job[1]), first[row]):
                results[w] = job[2] + int(begin[place])
    return results


def match(request):
    passages = request["passages"]
    names = {n: c for c, n in json.loads((ROOT / "models/wav2vec2/vocab.json").read_text("utf-8")).items()}
    numbers = {c: n for n, c in names.items()}
    letters, times = hear(request["files"], request["lengths"])
    send("progress", done=HEARD)
    heard, starts = heard_words(letters, names)

    book, owner = [], []
    for p, passage in enumerate(passages):
        for w, word in enumerate(passage.split(" ")):
            for part in spoken(word):
                book.append(part)
                owner.append((p, w))
    pairs = pin(book, heard)
    if len(pairs) < 0.25 * min(len(book), len(heard)) or len(pairs) < 5:
        raise ValueError("This recording does not seem to be the same as the book.")

    # Cut the work at pinned words, so that each part is short.
    codes = [[numbers[c] for c in word] for word in book]
    jobs = []
    edges = [(a, max(0, starts[b] - 5)) for a, b in pairs]
    here = 0
    while here < len(edges) - 1:
        next_ = here + 1
        if edges[next_][0] == edges[here][0] + 1:
            while (
                next_ + 1 < len(edges)
                and edges[next_ + 1][0] == edges[next_][0] + 1
                and edges[next_ + 1][0] - edges[here][0] <= 40
                and edges[next_ + 1][1] - edges[here][1] <= 1000
            ):
                next_ += 1
        (a, x), (b, y) = edges[here], edges[next_]
        size = 2 * sum(len(codes[w]) for w in range(a, b))
        if b - a > 1 and (size > 1.4 * (y - x) or y - x > 6000):
            # Too much text for the time, so some of it was not read aloud.
            b, y = a + 1, min(y, x + max(10, 5 * len(codes[a])))
        if y - x >= sum(len(codes[w]) for w in range(a, b)):
            jobs.append((a, b, x, y))
        here = next_
    begins = fit(jobs, letters, codes)

    # Printed words that make no sound begin with the next one.
    results = [[None] * len(p.split(" ")) for p in passages]
    for index, step in begins.items():
        p, w = owner[index]
        when = int(times[min(step, len(times) - 1)] * 100)
        if results[p][w] is None or when < results[p][w]:
            results[p][w] = when
    for words_ in results:
        found = [w for w in words_ if w is not None]
        if len(found) * 2 < len(words_):
            words_[:] = []
            continue
        later = None
        for i in range(len(words_) - 1, -1, -1):
            words_[i] = later = words_[i] if words_[i] is not None else later
        for i, w in enumerate(words_):
            words_[i] = words_[i - 1] if w is None else w
    send("matched", times=results)


def main():
    request = json.loads(Path(sys.argv[2]).read_text("utf-8"))
    if sys.argv[1] == "match":
        match(request)
        return
    for number, book in enumerate(request["books"]):
        try:
            send("info", book=number, details=info(**book))
        except Exception as error:
            send("info", book=number, details={"problem": str(error)})


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        traceback.print_exc()
        send("error", message=str(error))
        sys.exit(1)
