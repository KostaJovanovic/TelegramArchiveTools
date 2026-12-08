"""Speech to text with Whisper (faster-whisper), run by studio/audio.py in its own environment
(<data>/tools/whisper-venv): ReVision's own Python has no CUDA libraries.

usage: whisper-venv/Scripts/python.exe whisper_run.py MODEL_DIR [SERBIAN_MODEL_DIR]
  stdin: one JSON line per file, {"key": …, "path": …} (audio, or a video: its sound is read)
  stdout: one JSON line per file, {"key", "text", "lang", "secs", "segs", "model"[, "alt", "alt_model"][, "unsure"]}
  or {"key", "error"}; the first line says where it runs: {"ready": "cuda" | "cpu"}. The graphics card first; without
  it (no CUDA, or the card is full), the processor.
MODEL_DIR tells each file's language and writes it down. A Serbian one (or Croatian, Bosnian: Whisper often names
Serbian speech so) is also written down by SERBIAN_MODEL_DIR when given (a Whisper trained further on Serbian, loaded
on first need; it can't tell languages itself): "alt", which audio.py stitches with "text". A file whose language
Whisper is unsure of holds no speech: empty text, "unsure" its certainty.
"""
import json
import os
import sys
import sysconfig
from pathlib import Path

NO_SPEECH = 0.6     # a piece Whisper itself thinks holds no speech, and is unsure of its words: music, noise
UNSURE = -1.0
SERBIAN = {"sr", "hr", "bs"}
# below this, a file's language is too unsure to be speech (20 RGZM recordings: real speech 0.69-1.00, noise and
# music clips 0.16-0.61, the 0.61 one empty anyway)
SURE = 0.6


def cuda_dlls():
    """The cuBLAS and cuDNN DLLs pip put in site-packages/nvidia/*/bin (ctranslate2 doesn't look there on Windows)."""
    root = Path(sysconfig.get_paths()["purelib"]) / "nvidia"
    for b in root.glob("*/bin"):
        os.add_dll_directory(str(b))
        os.environ["PATH"] = str(b) + os.pathsep + os.environ["PATH"]


def load(model_dir):
    from faster_whisper import WhisperModel
    try:
        cuda_dlls()
        return WhisperModel(model_dir, device="cuda", compute_type="float16"), "cuda"
    except Exception as e:
        print(f"cuda: {type(e).__name__}: {e}", file=sys.stderr, flush=True)
        return WhisperModel(model_dir, device="cpu", compute_type="int8"), "cpu"


def say(**kw):
    sys.stdout.write(json.dumps(kw, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def write(model, audio, lang):
    """[[start second, text]] of the speech, and faster-whisper's info."""
    # vad_filter: silence and noise are skipped (Whisper invents words there); no conditioning on the text before: a
    # misheard phrase doesn't repeat to the end
    segs, info = model.transcribe(audio, language=lang, beam_size=5, vad_filter=True, condition_on_previous_text=False)
    # each piece kept with the second it starts at: the window plays the recording from there
    return [[round(s.start, 1), s.text.strip()] for s in segs
            if s.text.strip() and not (s.no_speech_prob > NO_SPEECH and s.avg_logprob < UNSURE)], info


def main():
    import av
    from faster_whisper.audio import decode_audio
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    model, where = load(sys.argv[1])
    sr_dir = sys.argv[2] if len(sys.argv) > 2 else None
    sr_model = None
    say(ready=where)
    for line in sys.stdin:
        j = json.loads(line)
        try:
            with av.open(j["path"]) as c:
                if not c.streams.audio:         # a video without a sound track: nothing to write down
                    say(key=j["key"], text="", lang="", secs=0)
                    continue
            audio = decode_audio(j["path"])
            try:                                # the language of the first 30 s of speech
                lang, _, probs = model.detect_language(audio, vad_filter=True)
            except Exception:                   # no speech found: transcribe() decides, as before
                lang, probs = None, []
            # how sure Whisper is of it, Serbian, Croatian and Bosnian counted as one (it splits Serbian speech
            # among the three); unsure: noise or music, over which Whisper writes subtitle credits and "thank you"
            sure = sum(p for x, p in probs if (x in SERBIAN if lang in SERBIAN else x == lang))
            if probs and sure < SURE:
                say(key=j["key"], text="", lang=lang, secs=round(len(audio) / 16000, 1), segs=[], unsure=round(sure, 2))
                continue
            kept, info = write(model, audio, lang)
            out = dict(key=j["key"], text=" ".join(x[1] for x in kept), lang=info.language,
                       secs=round(info.duration, 1), segs=kept, model=Path(sys.argv[1]).name)
            if sr_dir and lang in SERBIAN:      # the second version, for audio.py to stitch with the first
                if sr_model is None:
                    sr_model = load(sr_dir)[0]
                out.update(alt=" ".join(x[1] for x in write(sr_model, audio, "sr")[0]), alt_model=Path(sr_dir).name)
            say(**out)
        except Exception as e:      # one broken file (or a video without sound) must not stop the rest
            say(key=j["key"], error=f"{type(e).__name__}: {e}"[:300])


if __name__ == "__main__":
    main()
