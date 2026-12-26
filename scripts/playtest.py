#!/usr/bin/env python3
"""Run Ironscribe playtests and render local reports."""

import argparse
from datetime import datetime
from html import escape
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
CAMPAIGNS = {"oneshot": 1, "evening": 2, "saga": 3}
PRESETS = {
    "15m": "live_evening15m", "2h": "fast2h",
    "12h": "standard12h", "24h": "relaxed24h",
}
LABELS = {
    "hero": "Герой", "question": "Вопрос", "answer": "Мастер",
    "action": "Действие", "vote": "Голос", "roll": "Бросок",
    "resolution": "Мастер", "health": "Здоровье партии", "stage": "Этап",
    "skip": "Пропуск хода", "finish": "Финал", "error": "Ошибка",
}
STYLE = """
* { box-sizing: border-box }
body { background:#f6f2e9; color:#242522; font:16px/1.6 system-ui,sans-serif;
       max-width:76rem; margin:0 auto; padding:2rem clamp(1rem,4vw,4rem) }
h1,h2 { font-family:Georgia,serif; line-height:1.2 }
a { color:#165749 }
nav,section { background:#fffdf8; padding:1rem 1.4rem; border:1px solid #dcd5c7;
              border-radius:.7rem; margin:1rem 0 }
nav ul { padding-left:1.3rem; columns:2 16rem }
article { border-top:1px solid #e8dfd1; padding:.7rem 0 }
p { white-space:pre-wrap; overflow-wrap:anywhere; margin:.35rem 0 0 }
img { max-width:100%; height:auto; border-radius:.5rem }
figure { margin:1rem 0 }
"""


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--campaign", default="oneshot", help="oneshot,evening,saga")
    parser.add_argument("--scenario", choices=("starter", "generated"), default="starter")
    parser.add_argument("--tone", choices=("classic", "grim", "brutal"), default="classic")
    parser.add_argument("--theme")
    parser.add_argument("--window", choices=PRESETS, default="12h")
    parser.add_argument("--players", type=int, choices=(2, 3), default=2)
    parser.add_argument("--resolve", choices=("ready", "deadline"), default="ready")
    parser.add_argument("--timeout", type=int, default=900, help="seconds per campaign")
    parser.add_argument("--render", type=Path, help="rebuild reports in an existing batch")
    args = parser.parse_args()
    args.campaign = list(dict.fromkeys(args.campaign.split(",")))
    if any(mode not in CAMPAIGNS for mode in args.campaign):
        parser.error("--campaign requires oneshot, evening or saga (comma-separated)")
    if args.theme is not None and args.scenario != "generated":
        parser.error("--theme requires --scenario generated")
    if args.timeout <= 0:
        parser.error("--timeout must be positive")
    return args


def local_settings():
    allowed = {
        "LLM_API_KEY", "LLM_BASE_URL", "LLM_MODEL", "LLM_MODEL_DM", "LLM_MODEL_ROUTER",
        "LLM_MODEL_BUILDER", "LLM_MODEL_IMAGE", "LLM_REASONING_EFFORT", "LLM_REASONING_EFFORT_BUILDER", "LLM_ALLOW_PRIVATE_URLS",
        "HTTP_PROXY",
    }
    settings = {}
    source = ROOT / ".env.dev"
    if source.is_file():
        for line in source.read_text(encoding="utf-8-sig").splitlines():
            key, _, value = line.strip().removeprefix("export ").partition("=")
            if key.strip() in allowed:
                cleaned = []
                quote = ""
                for index, char in enumerate(value):
                    if quote:
                        cleaned.append(char)
                        if char == quote:
                            quote = ""
                    elif char in "\"'":
                        quote = char
                        cleaned.append(char)
                    elif char == "#" and index > 0 and value[index - 1].isspace():
                        break
                    else:
                        cleaned.append(char)
                try:
                    settings[key.strip()] = " ".join(shlex.split("".join(cleaned), comments=False))
                except ValueError:
                    raise ValueError(f"Некорректное значение {key.strip()} в .env.dev") from None
    for key in ("LLM_API_KEY", "LLM_BASE_URL"):
        if settings.get(key) in (None, "", "replace_me"):
            raise ValueError(f"Укажите тестовое значение {key} в .env.dev")
    if not (settings.get("LLM_MODEL_DM") or settings.get("LLM_MODEL")):
        raise ValueError("Укажите LLM_MODEL_DM или LLM_MODEL в .env.dev")
    return settings


def build_driver():
    cargo = shutil.which("cargo") or Path.home() / ".cargo" / "bin" / (
        "cargo.exe" if os.name == "nt" else "cargo"
    )
    build = subprocess.run(
        [cargo, "build", "--locked", "-p", "dnd-engine", "--example", "playtest",
         "--message-format=json-render-diagnostics"],
        cwd=ROOT, stdout=subprocess.PIPE, text=True, encoding="utf-8", check=True,
    )
    for line in build.stdout.splitlines():
        message = json.loads(line)
        if message.get("target", {}).get("name") == "playtest" and message.get("executable"):
            return Path(message["executable"]).resolve()
    raise ValueError("Cargo не вернул путь к программе плейтеста")


def run_mode(driver, directory, args, mode, settings):
    directory.mkdir()
    options = {
        "campaign": mode, "tone": args.tone, "preset": PRESETS[args.window], "generated": args.scenario == "generated",
        "theme": args.theme, "players": args.players, "deadline": args.resolve == "deadline",
    }
    env = {key: value for key, value in os.environ.items()
           if not key.upper().startswith(("LLM_", "TELEGRAM_", "DATABASE_", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"))}
    log = directory / "progress.jsonl"
    stderr_path = directory / "driver.stderr"
    redact = [settings[key] for key in ("LLM_API_KEY", "LLM_BASE_URL", "HTTP_PROXY") if settings.get(key)]
    failure = None
    try:
        with log.open("wb") as stream, stderr_path.open("wb") as errstream:
            try:
                result = subprocess.run(
                    [driver], cwd=directory, env={**env, **settings}, input=json.dumps(options).encode(),
                    stdout=stream, stderr=errstream, timeout=args.timeout, check=False,
                )
                if result.returncode:
                    failure = f"Движок завершился с кодом {result.returncode}."
            except subprocess.TimeoutExpired:
                failure = f"Превышен лимит времени ({args.timeout} с)."
            except OSError:
                failure = "Не удалось запустить программу плейтеста."
    finally:
        if failure:
            raw_stderr = stderr_path.read_text(encoding="utf-8", errors="replace")
            for value in redact:
                raw_stderr = raw_stderr.replace(value, "[скрыто]")
                raw_stderr = raw_stderr.replace(
                    json.dumps(value, ensure_ascii=False)[1:-1], "[скрыто]"
                )
            tail = raw_stderr[-4000:]
            if tail.strip():
                failure = f"{failure}\n{tail}"
        stderr_path.unlink(missing_ok=True)
    def redact_value(value):
        if isinstance(value, str):
            for secret in redact:
                value = value.replace(secret, "[скрыто]")
                value = value.replace(json.dumps(secret, ensure_ascii=False)[1:-1], "[скрыто]")
        elif isinstance(value, list):
            value = [redact_value(item) for item in value]
        elif isinstance(value, dict):
            value = {key: redact_value(item) for key, item in value.items()}
        return value

    entries = []
    dropped = 0
    for line in log.read_text(encoding="utf-8", errors="replace").split("\n"):
        if not line.strip():
            continue
        try:
            entries.append(redact_value(json.loads(line)))
        except json.JSONDecodeError:
            dropped += 1  # The final line may have been interrupted by the timeout.
    finish = next((entry for entry in reversed(entries) if entry["kind"] == "finish"), None)
    error = next((entry["text"] for entry in reversed(entries) if entry["kind"] == "error"), failure)
    if dropped and (finish is None or failure is not None):
        note = f"Потеряно строк лога: {dropped}."
        error = f"{error}\n{note}" if error else note
    if not finish and not error:
        error = "Кампания остановилась без финала."
    data = {"version": 1, "config": {**options, "window": args.window, "scenario": args.scenario},
            "error": error, "entries": entries}
    (directory / "run.json").write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
    log.unlink()
    return data


def hp(party):
    return ", ".join(f"{hero['name']} {hero['hp']}/{hero['max']} HP" for hero in party)


def summary(data):
    entries = data["entries"]
    mode = data["config"]["campaign"]
    last = next((entry for entry in reversed(entries) if entry["kind"] == "window"), None)
    final = next((entry for entry in reversed(entries) if entry["kind"] == "finish"), None)
    resolved = sum(entry["kind"] == "resolution" for entry in entries)
    health = next((entry["party"] for entry in reversed(entries) if entry["kind"] == "health"),
                  [entry for entry in entries if entry["kind"] == "hero"])
    outcome = final["outcome"] if final else "Результат отсутствует"
    status = data["error"].splitlines()[0][:200] if data["error"] else {
                               "victory": "Победа", "defeat": "Поражение", "tpk": "Гибель партии",
                               "pyrrhic": "Пиррова победа", "retreat": "Отступление",
                               "dark_twist": "Мрачная развязка", "partial": "Частичный исход"}.get(outcome, outcome)
    progress = f"{resolved} окон"
    if last:
        progress += f" · акт {last['act']}/{CAMPAIGNS[mode]} · {last['scene']}"
    if data["error"]:
        stage = next((entry["text"] for entry in reversed(entries) if entry["kind"] == "stage"), None)
        if stage:
            progress += f" · {stage}"
    return " · ".join(filter(None, (status, progress, hp(health))))


def document(title, content):
    return (f'<!doctype html><html lang="ru"><meta charset="utf-8"><meta name="viewport" '
            f'content="width=device-width, initial-scale=1"><title>{escape(title)}</title>'
            f'<style>{STYLE}</style><main>{content}</main></html>\n')


def entry_text(entry):
    kind = entry["kind"]
    if kind == "health":
        return hp(entry["party"])
    if kind == "hero":
        return hp([entry])
    if kind == "roll":
        return f"{entry['total']} · {entry['outcome'] or 'результат без проверки'}"
    if kind == "resolution":
        changes = [*entry["rolls"], *entry["changes"]]
        if entry["next_act"]:
            changes.append(f"Переход в акт {entry['next_act']}")
        return "\n".join(filter(None, [entry["text"], *changes, f"Следующая сцена: {entry['next_scene']}"]))
    return entry.get("text", "")


def escape_md(text):
    text = text.replace("\\", "\\\\")
    text = escape(text, quote=False)
    for char in ("[", "]", "(", ")"):
        text = text.replace(char, "\\" + char)
    return text


def render_run(directory, data):
    mode = data["config"]["campaign"]
    info = summary(data)
    config = data["config"]
    settings = f"{config['players']} игрока · {config['scenario']} · {config['tone']} · {config['window']} · {'deadline' if config['deadline'] else 'ready'}"
    html = [f'<a href="../index.html">Все партии</a><h1>{escape(mode)}</h1>',
            f"<p>{escape(settings)}</p><p>{escape(info)}</p>"]
    markdown = [f"# {mode}", settings, info]
    nav = []
    timeline = ["<section><h2>Подготовка</h2>"]
    for entry in data["entries"]:
        kind = entry["kind"]
        if kind == "window":
            step = int(entry["step"])
            title = f"Акт {entry['act']} · ход {step} · {entry['scene']}"
            nav.append(f'<li><a href="#step-{step}">{escape(title)}</a></li>')
            timeline.append(f'</section><section id="step-{step}"><h2>{escape(title)}</h2><p>{escape(entry["intro"])}</p>')
            markdown.extend((f"## {escape_md(title)}", escape_md(entry["intro"])))
        elif kind == "image":
            asset = (directory / entry["path"]).resolve()
            if asset.is_relative_to(directory.resolve() / "assets") and asset.is_file() and asset.suffix.lower() in {".png", ".jpg", ".jpeg", ".webp", ".gif"}:
                path = asset.relative_to(directory.resolve()).as_posix()
                caption = entry["text"]
                timeline.append(f'<figure><img src="{escape(path)}" alt="{escape(caption)}"><figcaption>{escape(caption)}</figcaption></figure>')
                markdown.append(f"![{escape_md(caption)}]({path})")
        else:
            label = " · ".join(filter(None, (LABELS[kind], entry.get("hero"))))
            detail = entry_text(entry)
            if detail:
                timeline.append(f"<article><strong>{escape(label)}</strong><p>{escape(detail)}</p></article>")
                markdown.append(f"**{escape_md(label)}**\n\n{escape_md(detail)}")
    if nav:
        html.append("<nav aria-label='Ходы'><ul>" + "".join(nav) + "</ul></nav>")
    (directory / "report.html").write_text(document(mode, "".join(html + timeline + ["</section>"])), encoding="utf-8")
    (directory / "report.md").write_text("\n\n".join(markdown) + "\n", encoding="utf-8")


def render_batch(directory):
    html = ["<h1>Плейтесты Ironscribe</h1>"]
    markdown = ["# Плейтесты Ironscribe"]
    rows = [(mode, directory / mode) for mode in CAMPAIGNS if (directory / mode / "run.json").is_file()]
    if not rows:
        raise ValueError("В папке нет run.json")
    for mode, folder in rows:
        data = json.loads((folder / "run.json").read_text(encoding="utf-8"))
        render_run(folder, data)
        info = summary(data)
        html.append(f'<section><h2><a href="{mode}/report.html">{mode}</a></h2><p>{escape(info)}</p></section>')
        markdown.append(f"- [{mode}]({mode}/report.md) · {info}")
    index = directory / "index.html"
    index.write_text(document("Плейтесты Ironscribe", "".join(html)), encoding="utf-8")
    (directory / "index.md").write_text("\n\n".join(markdown) + "\n", encoding="utf-8")
    print(index.resolve())


def main():
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")
    args = parse_args()
    if args.render:
        render_batch(args.render)
        return 0
    settings = local_settings()
    driver = build_driver()
    base = ROOT / ".dev-data" / "playtests"
    base.mkdir(parents=True, exist_ok=True)
    batch = Path(tempfile.mkdtemp(prefix=datetime.now().strftime("%Y-%m-%d_%H%M%S_"), dir=base))
    failed = False
    for mode in args.campaign:
        print(f"Играем {mode}…", flush=True)
        data = run_mode(driver, batch / mode, args, mode, settings)
        print(f"{mode} · {summary(data)}", flush=True)
        failed |= data["error"] is not None
        render_batch(batch)
    return int(failed)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
