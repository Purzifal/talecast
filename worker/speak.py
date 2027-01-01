"""Talecast's voice worker: speaks one passage at a time.

The app sends one JSON request per line and gets JSON events back:
    {"event": "words", "weights": [...]}   roughly how long each word takes
    {"event": "sound", "data": "..."}      48,000 Hz, 16-bit, one channel, base64
    {"event": "times", "times": [...]}     when each word starts, in seconds
    {"event": "done"}   or   {"event": "error", "message": "..."}

Based on VoxCPM2 (Apache 2.0). Voices are made with the Voices app.
"""

import base64
import contextlib
import json
import os
import re
import sys
import traceback
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CACHE = ROOT / "Cache"
BASE = ROOT / "models" / "VoxCPM2"
STOP = CACHE / "stop"  # the app makes this file to interrupt speech
sys.path.insert(0, str(ROOT / "engine" / "voxcpm-src"))

# Keep the real output for events. Anything libraries print goes to the log.
events = sys.stdout
sys.stdout = sys.stderr

import numpy as np
import soundfile as sf
import torch

if not hasattr(torch.jit, "script"):
    torch.jit.script = lambda function: function  # only a speed-up, removed from newer PyTorch

import words

STEPS = 8  # refining steps for each piece of sound


class Problem(Exception):
    """Something the user can fix. The message is shown on the page."""


def send(event, **details):
    print(json.dumps({"event": event, **details}), file=events, flush=True)


class Speaker:
    def __init__(self):
        from safetensors import safe_open
        from voxcpm.model.voxcpm2 import VoxCPM2Model

        # New layers are normally filled with random numbers. That takes many seconds, and
        # they are replaced by the real ones straight away.
        layers = [torch.nn.Linear, torch.nn.Embedding, torch.nn.modules.conv._ConvNd]
        usual = [layer.reset_parameters for layer in layers]
        for layer in layers:
            layer.reset_parameters = lambda self: None
        try:
            self.model = VoxCPM2Model.from_local(str(BASE), optimize=False)
        finally:
            for layer, reset in zip(layers, usual):
                layer.reset_parameters = reset
        self.rate = self.model.sample_rate
        self.loaded = None
        self.changed = []  # parts of the model that hold the current voice
        self.original = safe_open(str(BASE / "model.safetensors"), "pt")
        # A smaller reserve than the default makes every sound faster.
        for part in (self.model.base_lm, self.model.residual_lm):
            part.setup_cache(1, 1024, self.model.device, self.model._dtype())

    def use(self, voice):
        mark = (voice, os.path.getmtime(voice))
        if mark == self.loaded:
            return
        self.loaded = None
        for name in self.changed:  # put the original model back first
            self.model.get_submodule(name).weight.data.copy_(self.original.get_tensor(f"{name}.weight"))
        self.changed = []
        reference = CACHE / "reference.wav"
        sf.write(reference, self.blend(voice), 16_000)
        self.introduction = self.model.build_prompt_cache(reference_wav_path=str(reference))
        self.loaded = mark

    def blend(self, voice):
        from safetensors import safe_open

        with safe_open(voice, "pt") as file:
            about = file.metadata() or {}
            if about.get("base") != "VoxCPM2" or "reference_audio" not in file.keys():
                raise Problem("This voice was made for a different voice model.")
            for key in file.keys():
                if key.endswith(".lora_A"):
                    name = key.removesuffix(".lora_A")
                    weight = self.model.get_submodule(name).weight
                    self.changed.append(name)
                    down = file.get_tensor(key).to(weight.device, torch.float32)
                    up = file.get_tensor(f"{name}.lora_B").to(weight.device, torch.float32)
                    weight.data = (weight.data.float() + up @ down).to(weight.dtype)
            return file.get_tensor("reference_audio").numpy().astype(np.float32) / 32767

    def say(self, text):
        """Yields the speech in small pieces, as soon as each one is made."""
        pieces = self.model._generate_with_prompt_cache(
            target_text=text, prompt_cache=self.introduction, streaming=True, inference_timesteps=STEPS
        )
        with contextlib.closing(pieces):
            for piece, _, _ in pieces:
                yield piece.squeeze(0).numpy()


def weigh(shown, pairs):
    """Roughly how long each word takes to say, by the letters in its spoken form."""
    weights = []
    for word in shown:
        spoken = words.ready(word, pairs)
        weights.append(len(re.findall(r"\w", spoken)) + 1.5 if re.search(r"\w", spoken) else 0.01)
    return weights


def when(sound, rate, shown, weights):
    """Works out when each word starts, using the pauses in the finished speech."""
    step = rate // 100
    count = len(sound) // step
    if count == 0:
        return [0.0] * len(shown)
    level = np.sqrt((sound[: count * step].reshape(count, step) ** 2).mean(axis=1))
    speaking = level > np.percentile(level, 95) * 0.08

    # Tiny gaps inside words are not pauses.
    pauses, start = [], None
    for i, active in enumerate([*speaking, True]):
        if not active and start is None:
            start = i
        elif active and start is not None:
            if i - start >= 9 or start == 0 or i == count:
                pauses.append((start, i))
            else:
                speaking[start:i] = True
            start = None

    # Time only moves on while the voice is speaking.
    spoken = np.concatenate([[0], np.cumsum(speaking)])
    total = np.concatenate([[0], np.cumsum(weights)])
    places = total / total[-1] * spoken[-1]

    # A comma or full stop should fall on a real pause, so line them up.
    fixed = [(0.0, 0.0)]
    inner = [spoken[a] for a, b in pauses if a > 0 and b < count]
    for i, word in enumerate(shown[:-1]):
        if re.search(r"[,;:.!?…—–][\"'”’)\]]*$", word) and inner:
            shift = fixed[-1][1] - fixed[-1][0]
            nearest = min(inner, key=lambda pause: abs(pause - places[i + 1] - shift))
            if abs(nearest - places[i + 1] - shift) < 70 and nearest > fixed[-1][1]:
                fixed.append((places[i + 1], nearest))
    fixed.append((spoken[-1], spoken[-1]))
    places = np.interp(places[:-1], *zip(*fixed))
    return [round(float(np.searchsorted(spoken, p, side="right") - 1) / 100, 3) for p in places]


speaker = None


def ready(request):
    """Loads a voice ahead of time, so that it can speak at once."""
    global speaker
    first = speaker is None
    if first:
        speaker = Speaker()
    speaker.use(request["voice"])
    if first:  # the very first sounds are always slow to make
        for number, _ in enumerate(speaker.say("Hello there.")):
            if number == 3 or STOP.exists():
                break


def speak(request):
    settings = json.loads((ROOT / "settings.json").read_text(encoding="utf-8"))
    pairs = words.read_list(ROOT / "Pronunciations.txt")
    shown = request["text"].split()
    text = words.ready(" ".join(shown), pairs, settings.get("numbers_in_english", True))
    if not re.search(r"\w", text):
        return
    ready(request)
    weights = weigh(shown, pairs)
    send("words", weights=weights)
    sound = []
    for piece in speaker.say(text):
        if STOP.exists():
            return
        sound.append(piece)
        data = (np.clip(piece, -1, 1) * 32767).astype("<i2").tobytes()
        send("sound", data=base64.b64encode(data).decode())
    send("times", times=when(np.concatenate(sound), speaker.rate, shown, weights))


def main():
    for line in sys.stdin:
        request = json.loads(line)
        try:
            speak(request)
            send("done")
        except Problem as problem:
            send("error", message=str(problem))
        except torch.OutOfMemoryError:
            traceback.print_exc()
            send("error", message="The graphics card is out of memory. Close other AI apps or games and try again.")
        except Exception as error:
            traceback.print_exc()
            send("error", message=f"Something went wrong: {error}. Details are in Cache/voice.log.")


if __name__ == "__main__":
    main()
