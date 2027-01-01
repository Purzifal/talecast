"""Turns numbers into words, and applies the pronunciation list, before speaking.

    17 -> seventeen      in 2026 -> in twenty twenty-six      2026/y -> a year
    £4.50 -> four pounds fifty      4071/d -> four zero seven one

English only, with UK wording. Other text passes through unchanged.
"""

import re
from pathlib import Path

ONES = (
    "zero one two three four five six seven eight nine ten eleven twelve thirteen "
    "fourteen fifteen sixteen seventeen eighteen nineteen"
).split()
TENS = "- - twenty thirty forty fifty sixty seventy eighty ninety".split()
SCALES = [(10**12, "trillion"), (10**9, "billion"), (10**6, "million"), (1000, "thousand")]
ORDINALS = {
    "one": "first", "two": "second", "three": "third", "five": "fifth",
    "eight": "eighth", "nine": "ninth", "twelve": "twelfth",
}  # fmt: skip
MONTHS = (
    "January February March April May June July August September October November December"
).split()
MONTH = "(" + "|".join(f"{m}|{m[:3]}" for m in MONTHS) + r"|Sept)\b\.?"
YEAR = r"(1[1-9]\d\d|20\d\d)"
MONEY = {"£": ("pound", "penny", "pence"), "$": ("dollar", "cent", "cents"), "€": ("euro", "cent", "cents")}
SIZES = {"k": "thousand", "m": "million", "bn": "billion", "tn": "trillion"}
UNITS = {
    "km": "kilometre", "cm": "centimetre", "mm": "millimetre", "m": "metre", "kg": "kilogram", "g": "gram",
    "mg": "milligram", "ml": "millilitre", "l": "litre", "gb": "gigabyte", "mb": "megabyte", "tb": "terabyte",
    "hz": "hertz", "khz": "kilohertz", "mph": "miles per hour", "ft": "feet", "lb": "pound", "lbs": "pound",
}  # fmt: skip
FIXED = {"hertz", "kilohertz", "miles per hour", "feet"}  # the same for one or many
# Words ending in "s" that do not mean something is being counted.
NOT_COUNTED = set("was is has this its as us his hers yours ours theirs does thus plus unless always perhaps".split())
COUNTED = set("people men women children percent feet sheep fish more fewer other different new old".split())


def number(n):
    if n < 20:
        return ONES[n]
    if n < 100:
        return TENS[n // 10] + (f"-{ONES[n % 10]}" if n % 10 else "")
    if n < 1000:
        return f"{ONES[n // 100]} hundred" + (f" and {number(n % 100)}" if n % 100 else "")
    for size, name in SCALES:
        if n >= size:
            rest = n % size
            join = " and " if 0 < rest < 100 else " "
            return f"{number(n // size)} {name}" + (join + number(rest) if rest else "")


def ordinal(n):
    head, mark, last = re.match(r"(.*?)([ -]?)([a-z]+)$", number(n)).groups()
    last = ORDINALS.get(last) or (last[:-1] + "ieth" if last.endswith("y") else last + "th")
    return head + mark + last


def year(y):
    if y % 1000 < 10:
        return number(y)
    tail = "hundred" if y % 100 == 0 else f"oh {ONES[y % 100]}" if y % 100 < 10 else number(y % 100)
    return f"{number(y // 100)} {tail}"


def digits(text):
    return " ".join(ONES[int(d)] for d in text if d.isdigit())


def amount(text):
    """A plain number with optional commas and decimals."""
    whole, *parts = text.replace(",", "").split(".")
    if len(whole) > 15 or (len(whole) > 1 and whole[0] == "0"):
        words = digits(whole)
    else:
        words = number(int(whole or 0))
    return " point ".join([words] + [digits(p) for p in parts])


def plural(word, text):
    return word if text == "1" or word in FIXED else word + "s"


def counting(after):
    """Whether the next word shows that something is being counted."""
    word = re.match(r"\s+([a-z]+)", after)
    if not word or word[1] in NOT_COUNTED:
        return False
    return word[1] in COUNTED or (word[1].endswith("s") and not word[1].endswith("ss"))


def month(text):
    return next(m for m in MONTHS if m.startswith(text[:3]))


def numeric_date(m):
    a, b, y = int(m[1]), int(m[2]), int(m[3])
    if len(m[3]) == 2:
        y += 2000 if y < 50 else 1900
    if b > 12 >= a:  # can only be month first
        a, b = b, a
    if not (1 <= a <= 31 and 1 <= b <= 12):
        return m[0]
    return f"the {ordinal(a)} of {MONTHS[b - 1]}, {year(y)}"


def day_first(m):
    tail = f" {year(int(m[4]))}" if m[4] else ""
    lead = "" if m[1] else "the "
    return f"{m[1] or ''}{lead}{ordinal(int(m[2]))} of {month(m[3])}{tail}" if 1 <= int(m[2]) <= 31 else m[0]


def month_first(m):
    if not 1 <= int(m[2]) <= 31 or (not m[3] and not m[4] and counting(m.string[m.end() :])):
        return m[0]
    return f"{month(m[1])} the {ordinal(int(m[2]))}" + (f", {year(int(m[4]))}" if m[4] else "")


def year_after(m):
    return m[0] if counting(m.string[m.end() :]) else m[1] + year(int(m[2]))


def money(m):
    unit, coin, coins = MONEY[m[1]]
    whole, _, part = m[2].replace(",", "").partition(".")
    if m[3]:
        return f"{amount(m[2])} {SIZES.get(m[3].lower(), m[3].lower())} {unit}s"
    if len(part) == 2:
        pence = int(part)
        if int(whole) == 0 and pence:
            return f"{number(pence)} {coin if pence == 1 else coins}"
        words = f"{number(int(whole))} {plural(unit, whole)}"
        return words + (f" {number(pence)}" if pence >= 10 else f" and {number(pence)} {coin if pence == 1 else coins}" if pence else "")
    return f"{amount(m[2])} {plural(unit, m[2])}"


def clock(m):
    hour, minute, half = int(m[1]), int(m[2] or 0), (m[3] or "").lower().replace(".", "")
    if hour > 23 or minute > 59 or (half and hour > 12):
        return m[0]
    words = number(hour)
    if minute:
        words += f" oh {number(minute)}" if minute < 10 else f" {number(minute)}"
    elif not half:
        words += " o'clock" if 1 <= hour <= 12 else " hundred hours"
    return words + (f" {half[0]} m" if half else "")


def numbers(text):
    """Every number in the text, written as it should be said."""

    def swap(pattern, change, flags=0):
        nonlocal text
        text = re.sub(pattern, change, text, flags=flags)

    # What the user asked for always wins.
    swap(r"\b(\d{1,4})/y\b", lambda m: year(int(m[1])))
    swap(r"\b(\d[\d ,.-]*)/d\b", lambda m: digits(m[1]))

    # Dates and years
    swap(rf"\b{YEAR}-(\d\d)-(\d\d)\b", lambda m: f"{m[3]}/{m[2]}/{m[1]}")
    swap(r"(?<![\d/.])(\d{1,2})([/.-])(\d{1,2})\2(\d{4}|\d\d)(?![\d/]|\.\d)",
         lambda m: numeric_date(re.match(r"(\d+)\D(\d+)\D(\d+)", m[0])))  # fmt: skip
    swap(rf"\b(the )?(\d{{1,2}})(?:st|nd|rd|th)?(?: of)? {MONTH}(?:,? {YEAR}\b)?", day_first)
    swap(rf"\b{MONTH} (\d{{1,2}})(st|nd|rd|th)?\b(?![:.,]\d)(?:,? {YEAR}\b)?", month_first)
    swap(rf"\b{MONTH},? {YEAR}\b", lambda m: f"{month(m[1])} {year(int(m[2]))}")
    swap(r"\b(1[1-9]|20)(\d)0['’]?s\b", lambda m: many(year(int(m[1] + m[2] + "0"))))
    swap(r"['’]?\b([2-9])0['’]?s\b", lambda m: many(TENS[int(m[1])]))
    swap(rf"\b{YEAR}\s?[-–—]\s?{YEAR}\b",
         lambda m: f"{year(int(m[1]))} to {year(int(m[2]))}" if m[1] < m[2] else m[0])  # fmt: skip
    swap(rf"\b((?:from|between) ){YEAR}( to | until | and ){YEAR}\b(?!,\d|\.\d)",
         lambda m: m[0] if counting(m.string[m.end():]) else f"{m[1]}{year(int(m[2]))}{m[3]}{year(int(m[4]))}")  # fmt: skip
    swap(
        r"\b((?:in|since|by|from|until|till|before|after|during|circa|year|early|late|mid|spring|summer|autumn|winter"
        rf"|(?:spring|summer|autumn|winter|start|beginning|middle|end) of)[ -]){YEAR}\b(?!,\d|\.\d|[%/:-])",
        year_after,
        re.IGNORECASE,
    )

    # Money, times, phone numbers and measurements
    swap(r"([£$€])(\d[\d,]*(?:\.\d+)?)(?:\s?(k|m|bn|tn|thousand|million|billion|trillion)\b)?", money, re.IGNORECASE)
    swap(r"\b(\d{1,2}):(\d\d)(?::\d\d)?(?:\s?([ap]\.?m\b\.?))?", clock, re.IGNORECASE)
    swap(r"\b(\d{1,2})()\s?([ap]m)\b", clock, re.IGNORECASE)
    swap(r"(?<![\d.])(?:\+\d[\d ]{8,}\d|0\d[\d ]{7,}\d)\b",
         lambda m: ("plus " if m[0][0] == "+" else "") + ", ".join(digits(g) for g in m[0].split()))  # fmt: skip
    swap(r"(\d)\s?%", r"\1 percent")
    swap(r"(\d)\s?°\s?([CF])?\b", lambda m: f"{m[1]} degrees" + {"C": " Celsius", "F": " Fahrenheit"}.get(m[2], ""))
    swap(r"(?<![\w.,])([\d,.]*\d)\s?(" + "|".join(UNITS) + r")\b(?!['’])",
         lambda m: f"{m[1]} {plural(UNITS[m[2].lower()], m[1])}", re.IGNORECASE)  # fmt: skip
    swap(r"(?<![\d/])([13])/([24])(?![\d/])", lambda m: {
        "1/2": "one half", "1/4": "one quarter", "3/4": "three quarters"}.get(m[0], m[0]))  # fmt: skip

    # Everything else
    swap(r"\b(\d[\d,]*)(st|nd|rd|th)\b", lambda m: ordinal(int(m[1].replace(",", ""))))
    swap(r"(?<![\w.-])(\d+)\s?[-–]\s?(\d+)(?![\w-]|\.\d)", r"\1 to \2")
    swap(r"(?<![\w)-])[-−](?=\d)", "minus ")
    swap(r"(?<=[A-Za-z])(?=\d)|(?<=\d)(?=[A-Za-z])", " ")
    swap(r"\d{1,3}(?:,\d{3})+(?:\.\d+)?|\d+(?:\.\d+)*", lambda m: amount(m[0]))
    return text


def many(words):
    return words[:-1] + "ies" if words.endswith("y") else words + "s"


def respell(say):
    """Accepts spellings copied from a dictionary, such as tranz·lay·shn."""
    return re.sub(r"\s*[·•‧]\s*", "-", say.strip())


def read_list(path):
    """Reads lines such as:  Siobhan = shiv-awn"""
    if not Path(path).is_file():
        return []
    lines = Path(path).read_text(encoding="utf-8-sig").splitlines()
    pairs = [line.split("=", 1) for line in lines if "=" in line and not line.startswith("#")]
    return [(word.strip(), respell(say)) for word, say in pairs if word.strip() and say.strip()]


def pronounce(text, pairs):
    """Swaps whole words. Words in capitals, like IT, must match exactly."""
    if not pairs:
        return text
    exact = {word: say for word, say in pairs}
    loose = {word.lower(): say for word, say in pairs if not (word.isupper() and len(word) > 1)}
    words = sorted({word for word, _ in pairs}, key=len, reverse=True)
    pattern = r"(?<!\w)(?:" + "|".join(map(re.escape, words)) + r")(?!\w)"
    return re.sub(pattern, lambda m: exact.get(m[0]) or loose.get(m[0].lower(), m[0]), text, flags=re.IGNORECASE)


def ready(text, pairs=(), english=True):
    text = pronounce(text, pairs)
    return numbers(text) if english else text
