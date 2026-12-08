"""Who speaks when (pyannote speaker-diarization-community-1), run by studio/audio.py in its own environment
(<data>/tools/diarize-venv: PyTorch for the card, which the Whisper environment doesn't have).

usage: diarize-venv/Scripts/python.exe diarize_run.py MODEL_DIR
  stdin: one JSON line per file, {"key": …, "path": …} (audio, or a video: its sound is read)
  stdout: one JSON line per file, {"key", "turns": [[start, end, speaker], …]} (speaker: 0, 1, … in order of first
  speaking; one voice at a time, overlaps given to one of them) or {"key", "error"}; the first line says where it
  runs: {"ready": "cuda" | "cpu"}.
"""
import json
import os
import sys

# the model is on disk (MODEL_DIR): no call to Hugging Face, and pyannote's usage reporting off
os.environ["HF_HUB_OFFLINE"] = "1"
os.environ["PYANNOTE_METRICS_ENABLED"] = "0"
RATE = 16000


def decode(path):
    import av
    import numpy as np
    with av.open(path) as c:
        if not c.streams.audio:
            return np.zeros(0, np.float32)
        rs = av.AudioResampler(format="flt", layout="mono", rate=RATE)
        out = [f.to_ndarray().ravel() for fr in c.decode(audio=0) for f in rs.resample(fr)]
        out += [f.to_ndarray().ravel() for f in rs.resample(None)]
    return np.concatenate(out) if out else np.zeros(0, np.float32)


def say(**kw):
    sys.stdout.write(json.dumps(kw, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def main():
    import torch
    from pyannote.audio import Pipeline
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    pipe = Pipeline.from_pretrained(sys.argv[1])
    where = "cuda" if torch.cuda.is_available() else "cpu"
    pipe.to(torch.device(where))
    say(ready=where)
    for line in sys.stdin:
        j = json.loads(line)
        try:
            wav = decode(j["path"])
            if len(wav) < RATE:                 # under a second: nobody to tell apart
                say(key=j["key"], turns=[])
                continue
            out = pipe({"waveform": torch.from_numpy(wav)[None], "sample_rate": RATE})
            # pyannote 4: the "exclusive" version has one voice at a time, the one meant for lining up with a transcript
            ann = getattr(out, "exclusive_speaker_diarization", None) or getattr(out, "speaker_diarization", out)
            names, turns = {}, []
            for turn, _, who in ann.itertracks(yield_label=True):
                turns.append([round(turn.start, 2), round(turn.end, 2), names.setdefault(who, len(names))])
            say(key=j["key"], turns=turns)
        except Exception as e:      # one broken file must not stop the rest
            say(key=j["key"], error=f"{type(e).__name__}: {e}"[:300])


if __name__ == "__main__":
    main()
