#!/usr/bin/env python3
"""Deterministic static site, SEO, and GEO generator for Ironscribe.

Generates:
  - site/index.html (EN)
  - site/ru/index.html (RU)
  - site/404.html
  - site/sitemap.xml
  - site/llms.txt
  - site/index.md
  - site/ru/index.md

Run `python3 scripts/build-site.py --check` in CI to verify zero drift and
version/date sync against CHANGELOG.md.
"""

from __future__ import annotations

import argparse
import html
import json
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
SITE = ROOT / "site"

VERSION = "0.18.0"
RELEASE_DATE = "2026-12-26"
BASE_URL = "https://websanya.github.io/ironscribe"
REPO_URL = "https://github.com/websanya/ironscribe"
PERSON_ID = "https://websanya.ru/#/schema/person/d2396e7429f1981ab0b746873ae3a117"

CSP = (
    "default-src 'self'; "
    "script-src 'self'; "
    "style-src 'self'; "
    "font-src 'self'; "
    "img-src 'self' data:; "
    "object-src 'none'; "
    "base-uri 'self'; "
    "form-action 'none';"
)

CONTENT = {
    "en": {
        "lang": "en",
        "locale": "en_US",
        "locale_alt": "ru_RU",
        "asset_base": "",
        "canonical": f"{BASE_URL}/",
        "alt_url": f"{BASE_URL}/ru/",
        "md_url": f"{BASE_URL}/index.md",
        "og_image": f"{BASE_URL}/og-image.png",
        "og_alt": "Ironscribe. A miniature town stands on an open book in the rain. Play D&D 5e in your Telegram group.",
        "title": "Ironscribe, a Telegram bot for D&D 5e with an AI Dungeon Master",
        "title_clean": "Ironscribe, a Telegram bot for D&D 5e with an AI Dungeon Master",
        "description": "Self-hosted Telegram bot for D&D 5e in Russian. An AI Dungeon Master narrates, Rust rolls the dice and enforces rules, and everyone plays on their own schedule.",
        "skip": "Skip to content",
        "nav_story": "How it plays",
        "nav_install": "Install",
        "nav_faq": "Questions",
        "nav_github": "GitHub",
        "nav_primary": "Primary",
        "nav_language": "Language",
        "nav_footer": "Footer",
        "theme_label": "Switch between night and dawn",
        "h1": "Play D&D\u00a05e in your Telegram group",
        "lead": "An AI Dungeon Master runs the story in Russian, and code rolls the dice. Everyone takes a turn when they have time.",
        "cta_primary": "Run your own bot",
        "hero_hint": "Scroll to enter the town",
        "chat_label": "Example game translated from Russian",
        "chat_title": "Ashen Dawn",
        "chat_members": "4 players and Ironscribe",
        "stops": [
            (
                "tavern",
                "Talk all you like. The bot waits.",
                "Chat and plan as usual. When you're ready to act, reply to the DM's latest scene with what your character does.",
            ),
            (
                "stakes",
                "Know the risk before you roll",
                "You see the check, the DC and what happens if you fail. Tap Risk it and code rolls the d20, or Play it safe when a safer path exists. Freeform replies show stakes first; preset scene buttons roll instantly in one tap.",
            ),
            (
                "fork",
                "At a fork, the party votes",
                "Whoever is around decides, so nobody holds up the party. Torin wants the passage, Bran wants the bridge. Break the tie in the chat.",
            ),
            (
                "road",
                "Busy friends don't stop the story",
                "A turn usually stays open for 12 hours and closes early if everyone acts. Miss one and there's no penalty. Send /summary to catch up.",
            ),
            (
                "attic",
                "Enemies roll against your AC",
                "The Rust engine rolls enemy attacks against your AC and tracks HP. If your own roll falls a point or two short, it still works, at a cost.",
            ),
            (
                "ending",
                "Not every ending is kind",
                "When you generate an adventure, choose Classic, Grim or Brutal. Darker modes raise the chance of a grim twist, and Brutal makes 0 HP deadly.",
            ),
        ],
        "chat_composer": "Message",
        "chat": [
            {"at": 0, "who": "lyra", "text": "anyone up for D&D tonight?"},
            {"at": 0, "who": "torin", "text": "in, but I'm working late"},
            {"at": 0, "who": "elara", "text": "on the train, let's go"},
            {"at": 0, "who": "bran", "text": "`/new_oneshot medieval port, missing apprentices`"},
            {"at": 1.02, "who": "bot", "title": "The Broken Oar tavern", "text": "Rain pours outside. By the fire, locals argue over the guild's missing apprentices.", "ask": "What do you do?"},
            {"at": 1.16, "who": "torin", "text": "anyone else see the servant tugging his sleeve down?"},
            {"at": 1.3, "who": "elara", "text": "brb this is my stop"},
            {"at": 1.46, "who": "lyra", "reply": "The Broken Oar tavern", "text": "I buy the servant an ale and nudge his cuff back as I hand it over"},
            {"at": 2.0, "who": "bot", "title": "Stakes · Lyra", "text": "Understood: nudge the servant's cuff back unnoticed while handing him the ale.", "facts": [("Check", "Sleight of Hand"), ("Formula", "1d20+5"), ("Target", "DC 13"), ("If it fails", "he slips out the back door")], "keys": [("🎲 Risk it", True), ("🛡 Play it safe", False)]},
            {"at": 2.42, "who": "bot", "roll": "Lyra · 1d20+5 [14] = 19 against 13 · critical success", "text": "A raven tattoo with seven feathers sits on his wrist. He never notices you looking."},
            {"at": 3.0, "who": "bot", "title": "The west arch", "text": "A dark passage leads left under the arch. To the right, a lookout stands by the bridge.", "vote": [("passage", "Take the dark passage"), ("bridge", "Approach the lookout by the bridge")]},
            {"at": 3.14, "who": "torin", "text": "passage, obviously"},
            {"at": 3.26, "who": "bran", "text": "bridge. passages are where we die"},
            {"at": 3.3, "who": "bot", "when": "voted-passage", "text": "Route chosen: Take the dark passage."},
            {"at": 3.3, "who": "bot", "when": "voted-bridge", "text": "Route chosen: Approach the lookout by the bridge."},
            {"at": 3.66, "who": "bot", "when": "tie", "text": "Time's up. The captain's vote breaks the tie in favor of the bridge."},
            {"at": 4.02, "who": "bot", "when": "bridge", "title": "Parley at the bridge", "text": "The lookout offers to find you a guide to the attic. He wants a favor in return."},
            {"at": 4.02, "who": "bot", "when": "passage", "title": "Ambush in the alcove", "text": "The passage narrows. Bandits with ropes and hooks step out of the dark."},
            {"at": 4.18, "who": "bran", "when": "bridge", "text": "I ask what the favor is"},
            {"at": 4.18, "who": "lyra", "when": "passage", "text": "I throw sand in the leader's eyes"},
            {"at": 4.32, "who": "bot", "text": "Ready: Lyra, Bran, Elara · Waiting for: Torin"},
            {"at": 4.5, "who": "bot", "text": "Time's up. Torin misses this turn without penalty."},
            {"at": 4.64, "who": "torin", "text": "`/summary`"},
            {"at": 5.02, "who": "bot", "title": "Finale: the attic of the Crooked Key", "text": "The missing apprentices are trapped in a chalk circle. The altar bears the same raven you saw on the servant's wrist."},
            {"at": 5.18, "who": "torin", "text": "I get between the guardian and the apprentices and raise my shield"},
            {"at": 5.28, "who": "bot", "text": "Altar guardian attacks Torin (AC 16): d20(10)+5 = 15 -> MISS"},
            {"at": 5.44, "who": "bran", "text": "I drag the apprentices out of the circle"},
            {"at": 5.58, "who": "bot", "roll": "Bran · 1d20+2 [12] = 14 against 15 · success with a cost", "text": "You haul them clear, but the guardian's staff catches you in the ribs."},
            {"at": 6.02, "who": "bot", "title": "Pyrrhic victory", "text": "The apprentices are safe. From the attic window you watch the docks burn."},
            {"at": 6.2, "who": "elara", "text": "same time next week?"},
            {"at": 6.34, "who": "torin", "text": "start without me, I'll catch up in the morning"},
        ],
        "heroes": {"torin": "Torin", "lyra": "Lyra", "bran": "Bran", "elara": "Elara"},
        "features": [
            "Dice rolls and 5e rules in Rust",
            "Checks and consequences shown before you commit",
            "Turns with deadlines, pause and recap",
            "Party votes",
            "The starter tavern's floor plan via /map",
            "Classic, Grim and Brutal campaign tones",
            "Ready-made characters in four classes via /join",
        ],
        "install_h2": "Set up your table",
        "install_steps": [
            "Create a bot with @BotFather. Leave Group Privacy on.",
            "Choose a model that supports tool calling. Get an API key from OpenRouter, Google AI Studio or OpenAI.",
            "Copy `.env.example` to `.env`. Set the bot token, API URL, API key and model name. Clear `LLM_MODEL_ROUTER` unless you use OpenRouter. Then start the bot.",
            "Add the bot to your group. Send `/new_oneshot` and a theme for your own story, or `/new_oneshot starter` to play this one.",
        ],
        "tab_sqlite": "SQLite",
        "tab_postgres": "Postgres 19",
        "tab_source": "From source",
        "copy_label": "Copy",
        "copied_label": "Copied",
        "code_sqlite": (
            "git clone https://github.com/websanya/ironscribe.git\n"
            "cd ironscribe\n"
            "cp .env.example .env\n"
            "# Set TELEGRAM_BOT_TOKEN, LLM_BASE_URL, LLM_API_KEY, LLM_MODEL_DM\n"
            "docker compose --profile sqlite up -d"
        ),
        "code_postgres": (
            "git clone https://github.com/websanya/ironscribe.git\n"
            "cd ironscribe\n"
            "cp .env.example .env\n"
            "# Set POSTGRES_PASSWORD, TELEGRAM_BOT_TOKEN, and LLM_* variables\n"
            "docker compose --profile postgres up -d"
        ),
        "code_source": (
            "cargo build --release --locked -p dnd-app\n"
            "set -a && source .env && set +a\n"
            "./target/release/ironscribe"
        ),
        "faq_h2": "Before the first roll",
        "faqs": [
            (
                "Can we play in English?",
                "Games and menus are in Russian only. The chat here is translated into English.",
            ),
            (
                "Will the bot treat normal chat as actions?",
                "No. Leave Group Privacy on and talk as usual. To take your turn, reply to the DM's latest scene.",
            ),
            (
                "Can the AI fudge a roll?",
                "No. The Rust engine rolls the dice and shows the result with your modifiers in the chat.",
            ),
            (
                "Can I bring my own character?",
                "You can't upload a character sheet in Telegram. Send /join to pick a fighter, rogue, cleric or wizard. Use /rename to change your character's name.",
            ),
            (
                "What does it cost?",
                "Ironscribe is free and open source. You cover hosting and any fees your model provider charges.",
            ),
        ],
        "footer_note": f"Ironscribe v{VERSION} by Alexander Goncharov (websanya). Dual-licensed MIT / Apache-2.0.",
        "footer_links": [
            ("GitHub", REPO_URL),
            ("README (EN)", f"{REPO_URL}/blob/main/README.md"),
            ("Changelog", f"{REPO_URL}/blob/main/CHANGELOG.md"),
            ("llms.txt", f"{BASE_URL}/llms.txt"),
            ("Markdown mirror", f"{BASE_URL}/index.md"),
            ("websanya.ru", "https://websanya.ru/"),
        ],
    },
    "ru": {
        "lang": "ru",
        "locale": "ru_RU",
        "locale_alt": "en_US",
        "asset_base": "../",
        "canonical": f"{BASE_URL}/ru/",
        "alt_url": f"{BASE_URL}/",
        "md_url": f"{BASE_URL}/ru/index.md",
        "og_image": f"{BASE_URL}/og-image-ru.png",
        "og_alt": "Ironscribe. На страницах раскрытой книги под дождем стоит городок. D&D 5e в группе Telegram.",
        "title": "Ironscribe, Telegram-бот для D&D 5e с ИИ-мастером",
        "title_clean": "Ironscribe, Telegram-бот для D&D 5e с ИИ-мастером",
        "description": "Играйте в D&D 5e в группе Telegram, когда есть время. ИИ-мастер описывает сцены, а движок на Rust бросает кубики, применяет правила и следит за ходами.",
        "skip": "Перейти к содержимому",
        "nav_story": "Как играть",
        "nav_install": "Запуск",
        "nav_faq": "Вопросы",
        "nav_github": "GitHub",
        "nav_primary": "Основная навигация",
        "nav_language": "Язык",
        "nav_footer": "Ссылки в подвале",
        "theme_label": "Переключить ночь и рассвет",
        "h1": "D&D\u00a05e в\u00a0группе Telegram",
        "lead": "ИИ-мастер ведет историю, а кубики бросает код. Каждый ходит, когда есть время.",
        "cta_primary": "Запустить своего бота",
        "hero_hint": "Листайте, чтобы попасть в город",
        "chat_label": "Пример игры в чате",
        "chat_title": "Пепельный рассвет",
        "chat_members": "4 игрока и Ironscribe",
        "stops": [
            (
                "tavern",
                "Болтайте сколько угодно. Бот подождет.",
                "Обсуждайте план прямо в чате. Когда решите сходить, ответьте реплаем на сцену и напишите, что делает персонаж.",
            ),
            (
                "stakes",
                "Риск виден до броска",
                "Сначала вы видите проверку, сложность DC и цену провала. Нажмите «Рискнуть», чтобы движок бросил кубик, или «Безопасно», если можно обойтись без броска. Для свободных ответов бот сначала показывает ставки, а готовые кнопки сцены бросают кубик в одно нажатие.",
            ),
            (
                "fork",
                "На развилке отряд голосует",
                "Решают те, кто на связи, так что игра не встает. Торин за темный ход, Бран за мост. Решите спор в чате.",
            ),
            (
                "road",
                "Занятой друг не остановит игру",
                "Обычно на ход дают 12 часов, а если все сходили, он закрывается раньше. За пропуск штрафа нет. Команда /summary покажет, что вы пропустили.",
            ),
            (
                "attic",
                "Враги бьют по вашему AC",
                "Атаки врагов против вашего AC и урон считает движок на Rust. Бросок на пару очков ниже сложности все равно проходит, но с ценой.",
            ),
            (
                "ending",
                "Не каждый финал добрый",
                "Для нового приключения выберите тон: «Классика», «Мрачный» или «Без пощады». Чем он жестче, тем чаще в сюжете темный поворот, а «Без пощады» грозит гибелью при 0 HP.",
            ),
        ],
        "chat_composer": "Сообщение",
        "chat": [
            {"at": 0, "who": "lyra", "text": "кто сегодня в днд?"},
            {"at": 0, "who": "torin", "text": "я с вами, только смена до ночи"},
            {"at": 0, "who": "elara", "text": "я в метро, давайте"},
            {"at": 0, "who": "bran", "text": "`/new_oneshot средневековый порт, пропали ученики`"},
            {"at": 1.02, "who": "bot", "title": "Таверна «Сломанное весло»", "text": "За окном ливень. У камина спорят о пропавших учениках гильдии.", "ask": "Что делаете?"},
            {"at": 1.16, "who": "torin", "text": "видели, как слуга рукав одергивает?"},
            {"at": 1.3, "who": "elara", "text": "сек, моя остановка"},
            {"at": 1.46, "who": "lyra", "reply": "Таверна «Сломанное весло»", "text": "Ставлю слуге кружку и незаметно сдвигаю ему рукав"},
            {"at": 2.0, "who": "bot", "title": "Ставки · Лира", "text": "Понял так: незаметно сдвинуть рукав слуги, пока он берет кружку.", "facts": [("Проверка", "Ловкость рук"), ("Формула", "1d20+5"), ("Цель", "DC 13"), ("Цена провала", "слуга уйдет через черный ход")], "keys": [("🎲 Рискнуть", True), ("🛡 Безопасно", False)]},
            {"at": 2.42, "who": "bot", "roll": "Лира · 1d20+5 [14] = 19 против 13 · критический успех", "text": "На запястье татуировка ворона с семью перьями. Слуга так ничего и не заметил."},
            {"at": 3.0, "who": "bot", "title": "Западная арка", "text": "Под аркой развилка. Слева темный ход, справа у моста стоит дозорный.", "vote": [("passage", "Свернуть в темный ход"), ("bridge", "Выйти к дозорному у моста")]},
            {"at": 3.14, "who": "torin", "text": "в темный ход, конечно"},
            {"at": 3.26, "who": "bran", "text": "я за мост. в таких проходах нас обычно убивают"},
            {"at": 3.3, "who": "bot", "when": "voted-passage", "text": "Выбран маршрут «Свернуть в темный ход»."},
            {"at": 3.3, "who": "bot", "when": "voted-bridge", "text": "Выбран маршрут «Выйти к дозорному у моста»."},
            {"at": 3.66, "who": "bot", "when": "tie", "text": "Время вышло, голоса поровну. Решает капитан: мост."},
            {"at": 4.02, "who": "bot", "when": "bridge", "title": "Переговоры у моста", "text": "Дозорный обещает найти проводника на чердак. Взамен просит об услуге."},
            {"at": 4.02, "who": "bot", "when": "passage", "title": "Засада в нише", "text": "Ход сужается. Из темноты выходят бандиты с веревками и крючьями."},
            {"at": 4.18, "who": "bran", "when": "bridge", "text": "Спрашиваю, что за услуга"},
            {"at": 4.18, "who": "lyra", "when": "passage", "text": "Бросаю песок в глаза главарю"},
            {"at": 4.32, "who": "bot", "text": "Готовы: Лира, Бран, Элара · Ждем: Торин"},
            {"at": 4.5, "who": "bot", "text": "Время вышло. Торин пропускает ход без штрафа."},
            {"at": 4.64, "who": "torin", "text": "`/summary`"},
            {"at": 5.02, "who": "bot", "title": "Финал: чердак «Кривого ключа»", "text": "Пропавшие ученики заперты в меловом круге. На алтаре тот же ворон, что и на запястье слуги."},
            {"at": 5.18, "who": "torin", "text": "Встаю между хранителем и учениками, поднимаю щит"},
            {"at": 5.28, "who": "bot", "text": "Хранитель алтаря атакует Торина (AC 16): d20(10)+5 = 15 -> МИМО"},
            {"at": 5.44, "who": "bran", "text": "Вытаскиваю учеников из круга"},
            {"at": 5.58, "who": "bot", "roll": "Бран · 1d20+2 [12] = 14 против 15 · успех с ценой", "text": "Вы вытаскиваете учеников из круга. Хранитель бьет вас посохом по ребрам."},
            {"at": 6.02, "who": "bot", "title": "Пиррова победа", "text": "Ученики спасены. Из окна чердака видно, как горят причалы."},
            {"at": 6.2, "who": "elara", "text": "через неделю в то же время?"},
            {"at": 6.34, "who": "torin", "text": "запускай следующий, я утром подтянусь"},
        ],
        "heroes": {"torin": "Торин", "lyra": "Лира", "bran": "Бран", "elara": "Элара"},
        "features": [
            "Броски кубиков и правила 5e на Rust",
            "Сложность проверки и цена провала до броска",
            "Время на ход, пауза и краткая сводка",
            "Голосования отряда",
            "План таверны из стартового приключения по команде /map",
            "Тоны кампании: «Классика», «Мрачный», «Без пощады»",
            "Готовые персонажи четырех классов по команде /join",
        ],
        "install_h2": "Соберите свой стол",
        "install_steps": [
            "Создайте бота через @BotFather. Оставьте режим Group Privacy включенным.",
            "Выберите модель с поддержкой tool calling. Получите API-ключ в OpenRouter, Google AI Studio или OpenAI.",
            "Скопируйте `.env.example` в `.env`. Укажите токен бота, адрес API, ключ и название модели. Если у вас не OpenRouter, очистите `LLM_MODEL_ROUTER`. Затем запустите бота.",
            "Добавьте бота в группу. Отправьте `/new_oneshot` и тему, чтобы получить свою историю, или `/new_oneshot старт`, чтобы сыграть в эту.",
        ],
        "tab_sqlite": "SQLite",
        "tab_postgres": "Postgres 19",
        "tab_source": "Из исходников",
        "copy_label": "Копировать",
        "copied_label": "Скопировано",
        "code_sqlite": (
            "git clone https://github.com/websanya/ironscribe.git\n"
            "cd ironscribe\n"
            "cp .env.example .env\n"
            "# Заполните TELEGRAM_BOT_TOKEN, LLM_BASE_URL, LLM_API_KEY, LLM_MODEL_DM\n"
            "docker compose --profile sqlite up -d"
        ),
        "code_postgres": (
            "git clone https://github.com/websanya/ironscribe.git\n"
            "cd ironscribe\n"
            "cp .env.example .env\n"
            "# Заполните POSTGRES_PASSWORD, TELEGRAM_BOT_TOKEN и LLM_*\n"
            "docker compose --profile postgres up -d"
        ),
        "code_source": (
            "cargo build --release --locked -p dnd-app\n"
            "set -a && source .env && set +a\n"
            "./target/release/ironscribe"
        ),
        "faq_h2": "Перед первым броском",
        "faqs": [
            (
                "Бот примет обычное сообщение за заявку?",
                "Нет. Оставьте Group Privacy включенным и общайтесь как обычно. Чтобы заявить действие, ответьте на сообщение мастера с текущей сценой.",
            ),
            (
                "Может ли ИИ подкрутить бросок?",
                "Нет. Кубики бросает движок на Rust. В чате видно, что выпало на кубике и какие модификаторы сработали.",
            ),
            (
                "Можно играть своим персонажем?",
                "Загрузить свой лист персонажа через бота пока нельзя. Отправьте /join, чтобы выбрать воина, плута, жреца или мага, а имя можно сменить через /rename.",
            ),
            (
                "Сколько это стоит?",
                "Бот бесплатный, исходный код открыт. Расходы зависят от хостинга и тарифов провайдера модели.",
            ),
        ],
        "footer_note": f"Ironscribe v{VERSION}, автор Александр Гончаров (websanya). Двойная лицензия MIT / Apache-2.0.",
        "footer_links": [
            ("GitHub", REPO_URL),
            ("README (RU)", f"{REPO_URL}/blob/main/README.ru.md"),
            ("История версий", f"{REPO_URL}/blob/main/CHANGELOG.md"),
            ("llms.txt", f"{BASE_URL}/llms.txt"),
            ("Markdown-версия", f"{BASE_URL}/ru/index.md"),
            ("websanya.ru", "https://websanya.ru/"),
        ],
    },
}


FOOTER_IDEA = {
    "en": ("Nikita Tarasov", "https://github.com/e1ementar"),
    "ru": ("Никиты Тарасова", "https://github.com/e1ementar"),
}
FOOTER_DESIGN = {
    "en": ("Dmitrii Kopenkin", "https://github.com/kopenkinda"),
    "ru": ("Дмитрия Копенкина", "https://github.com/kopenkinda"),
}
# Curated human contributors only; dependabot[bot] is excluded by design.
CONTRIBUTORS = {
    "en": [
        ("Nikita Tarasov", "https://github.com/e1ementar", "@e1ementar"),
        ("Dmitrii Kopenkin", "https://github.com/kopenkinda", "@kopenkinda"),
    ],
    "ru": [
        ("Никита Тарасов", "https://github.com/e1ementar", "@e1ementar"),
        ("Дмитрий Копенкин", "https://github.com/kopenkinda", "@kopenkinda"),
    ],
}


def format_contributors_html(lang: str) -> str:
    """Join 1, 2 or 3+ contributor entries with commas and a final and / и."""
    items = [f'{full} (<a href="{href}">{handle}</a>)' for full, href, handle in CONTRIBUTORS[lang]]
    joiner = " и " if lang == "ru" else " and "
    if len(items) < 2:
        return "".join(items)
    return ", ".join(items[:-1]) + joiner + items[-1]


def format_contributors_md(lang: str) -> str:
    """Markdown mirror of the contributor list."""
    items = [f"[{full}]({href})" for full, href, _ in CONTRIBUTORS[lang]]
    joiner = " и " if lang == "ru" else " and "
    if len(items) < 2:
        return "".join(items)
    return ", ".join(items[:-1]) + joiner + items[-1]


def footer_credits_html(lang: str) -> str:
    """Fixed idea and design credits for the footer, never escaped."""
    idea_name, idea_url = FOOTER_IDEA[lang]
    design_name, design_url = FOOTER_DESIGN[lang]
    if lang == "ru":
        return f'Идея <a href="{idea_url}">{idea_name}</a>. Дизайн <a href="{design_url}">{design_name}</a>.'
    return f'Idea by <a href="{idea_url}">{idea_name}</a>. Design by <a href="{design_url}">{design_name}</a>.'


def footer_credits_md(lang: str) -> str:
    """Fixed idea and design credits as a Markdown line."""
    idea_name, idea_url = FOOTER_IDEA[lang]
    design_name, design_url = FOOTER_DESIGN[lang]
    if lang == "ru":
        return f"Идея [{idea_name}]({idea_url}). Дизайн [{design_name}]({design_url})."
    return f"Idea by [{idea_name}]({idea_url}). Design by [{design_name}]({design_url})."


def build_json_ld(lang: str) -> str:
    c = CONTENT[lang]
    is_ru = lang == "ru"
    person = {
        "@type": "Person",
        "@id": PERSON_ID,
        "url": "https://websanya.ru/",
        "name": "Александр Гончаров" if is_ru else "Alexander Goncharov",
        "alternateName": (
            ["websanya", "Alexander Goncharov", "Вебсаня"]
            if is_ru
            else ["websanya", "Александр Гончаров", "Вебсаня"]
        ),
        "sameAs": [
            "https://github.com/websanya",
            "https://t.me/websanya",
            "https://habr.com/ru/users/websanya/",
            "https://contacts.usetech.ru/websanya/",
        ],
    }
    software = {
        "@type": ["SoftwareApplication", "SoftwareSourceCode"],
        "@id": f"{c['canonical']}#software",
        "name": "Ironscribe",
        "description": c["description"],
        "url": c["canonical"],
        "codeRepository": REPO_URL,
        "programmingLanguage": "Rust",
        "applicationCategory": "GameApplication",
        "operatingSystem": "Linux, macOS, Docker",
        "softwareVersion": VERSION,
        "datePublished": RELEASE_DATE,
        "dateModified": RELEASE_DATE,
        "license": "https://opensource.org/license/mit",
        "downloadUrl": f"{REPO_URL}/releases",
        "installUrl": f"{c['canonical']}#install",
        "softwareRequirements": "Docker or Rust 1.94+, Telegram Bot API token, OpenAI-compatible LLM API key",
        "softwareHelp": f"{REPO_URL}/blob/main/{'README.ru.md' if is_ru else 'README.md'}",
        "screenshot": f"{BASE_URL}/assets/world-night.webp",
        "featureList": c["features"],
        "author": {"@id": PERSON_ID},
        "contributor": [
            {"@type": "Person", "name": full, "url": href}
            for full, href, _ in CONTRIBUTORS[lang]
        ],
        "offers": {"@type": "Offer", "price": "0", "priceCurrency": "USD"},
    }
    webpage = {
        "@type": "WebPage",
        "@id": f"{c['canonical']}#webpage",
        "url": c["canonical"],
        "name": c["title_clean"],
        "description": c["description"],
        "inLanguage": "ru-RU" if is_ru else "en-US",
        "isPartOf": {"@id": "https://websanya.github.io/#website"},
        "mainEntity": {"@id": f"{c['canonical']}#software"},
        "primaryImageOfPage": {"@type": "ImageObject", "url": c["og_image"]},
        "relatedLink": ["https://websanya.ru/", c["alt_url"]],
        "datePublished": RELEASE_DATE,
        "dateModified": RELEASE_DATE,
    }
    graph = {"@context": "https://schema.org", "@graph": [person, software, webpage]}
    return json.dumps(graph, ensure_ascii=False, indent=2).replace("</", "<\\/")


def rich(text: str) -> str:
    """Escape text and turn `code` spans into <code>."""
    return re.sub(r"`([^`]+)`", r"<code>\1</code>", html.escape(text))


def render_message(c: dict, m: dict) -> str:
    who = m["who"]
    name = "Ironscribe" if who == "bot" else c["heroes"][who]
    when = f' data-when="{m["when"]}"' if "when" in m else ""
    parts = [f'<p class="who">{html.escape(name)}</p>']
    if "reply" in m:
        parts.append(f'<p class="quote">{html.escape(m["reply"])}</p>')
    if "title" in m:
        parts.append(f'<p class="scene">{html.escape(m["title"])}</p>')
    if "roll" in m:
        parts.append(f'<p class="roll">{html.escape(m["roll"])}</p>')
    if "text" in m:
        parts.append(f'<p>{rich(m["text"])}</p>')
    if "ask" in m:
        parts.append(f'<p class="ask">{html.escape(m["ask"])}</p>')
    if "facts" in m:
        rows = "".join(f"<div><dt>{html.escape(k)}</dt><dd>{html.escape(v)}</dd></div>" for k, v in m["facts"])
        parts.append(f"<dl>{rows}</dl>")
    if "keys" in m:
        keys = "".join(
            f'<span class="key{" is-pressed" if pressed else ""}">{html.escape(k)}</span>' for k, pressed in m["keys"]
        )
        parts.append(f'<div class="keys" aria-hidden="true">{keys}</div>')
    if "vote" in m:
        keys = "".join(
            f'<button class="key" type="button" data-vote="{k}" aria-pressed="false">{html.escape(v)}</button>'
            for k, v in m["vote"]
        )
        parts.append(f'<div class="keys keys-stacked">{keys}</div>')
    return f'            <li class="msg {who}" data-at="{m["at"]}"{when}>{"".join(parts)}</li>'


def render_install(c: dict) -> str:
    tabs = [("sqlite", c["tab_sqlite"]), ("postgres", c["tab_postgres"]), ("source", c["tab_source"])]
    buttons = "\n".join(
        f'              <button id="tab-{k}" role="tab" type="button" aria-selected="{"true" if i == 0 else "false"}" '
        f'aria-controls="panel-{k}" tabindex="{0 if i == 0 else -1}">{html.escape(label)}</button>'
        for i, (k, label) in enumerate(tabs)
    )
    panels = "\n".join(
        f'            <div id="panel-{k}" role="tabpanel" aria-labelledby="tab-{k}" class="code"{"" if i == 0 else " hidden"}>\n'
        f'              <button class="copy" type="button" data-copy-target="code-{k}" '
        f'data-copied-label="{html.escape(c["copied_label"])}">{html.escape(c["copy_label"])}</button>\n'
        f'              <pre tabindex="0"><code id="code-{k}">{html.escape(c[f"code_{k}"])}</code></pre>\n'
        f"            </div>"
        for i, (k, _) in enumerate(tabs)
    )
    return (
        f'            <div class="tabs" role="tablist" aria-label="{html.escape(c["nav_install"])}">\n{buttons}\n'
        f"            </div>\n{panels}"
    )


def render_page(lang: str) -> str:
    c = CONTENT[lang]
    ab = c["asset_base"]
    en_href = "./" if lang == "en" else "../"
    ru_href = "ru/" if lang == "en" else "./"
    en_current = ' aria-current="page"' if lang == "en" else ""
    ru_current = ' aria-current="page"' if lang == "ru" else ""

    stops_html = "\n".join(
        f'          <section class="stop" id="{key}">\n'
        f'            <div class="note">\n'
        f"              <h2>{html.escape(title)}</h2>\n"
        f"              <p>{html.escape(body)}</p>\n"
        f"            </div>\n"
        f"          </section>"
        for key, title, body in c["stops"]
    )
    chat_html = "\n".join(render_message(c, m) for m in c["chat"])
    steps = [f"          <li>{rich(step)}" for step in c["install_steps"]]
    steps[2] += "\n" + render_install(c) + "\n          "
    steps_html = "</li>\n".join(steps) + "</li>"
    faq_html = "\n".join(
        f"          <h3>{html.escape(q)}</h3>\n          <p>{html.escape(a)}</p>" for q, a in c["faqs"]
    )
    footer_links_html = "\n".join(
        f'      <a href="{html.escape(url)}">{html.escape(label)}</a>' for label, url in c["footer_links"]
    )
    contributors_html = format_contributors_html(lang)
    footer_credits = footer_credits_html(lang)

    return f"""<!DOCTYPE html>
<html lang="{c['lang']}" data-asset-base="{ab}">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta http-equiv="Content-Security-Policy" content="{CSP}">
  <meta name="color-scheme" content="dark light">
  <meta id="meta-theme-color" name="theme-color" content="#0b1017">
  <title>{html.escape(c['title_clean'])}</title>
  <meta name="description" content="{html.escape(c['description'])}">
  <link rel="canonical" href="{c['canonical']}">
  <link rel="alternate" hreflang="en" href="{BASE_URL}/">
  <link rel="alternate" hreflang="ru" href="{BASE_URL}/ru/">
  <link rel="alternate" hreflang="x-default" href="{BASE_URL}/">
  <link rel="alternate" type="text/markdown" href="{c['md_url']}">
  <link rel="me" href="https://websanya.ru/">
  <link rel="me" href="https://github.com/websanya">
  <link rel="icon" href="{ab}favicon.ico" sizes="32x32">
  <link rel="icon" type="image/png" sizes="48x48" href="{ab}favicon-48x48.png">
  <link rel="icon" type="image/svg+xml" href="{ab}favicon.svg" sizes="any">
  <link rel="apple-touch-icon" sizes="180x180" href="{ab}apple-touch-icon.png">
  <link rel="manifest" href="{ab}site.webmanifest">
  <link rel="preload" as="font" type="font/woff2" href="{ab}fonts/alegreya-{"cyrillic" if lang == "ru" else "latin"}.woff2" crossorigin>
  <meta property="og:type" content="website">
  <meta property="og:site_name" content="Ironscribe">
  <meta property="og:title" content="{html.escape(c['title_clean'])}">
  <meta property="og:description" content="{html.escape(c['description'])}">
  <meta property="og:url" content="{c['canonical']}">
  <meta property="og:locale" content="{c['locale']}">
  <meta property="og:locale:alternate" content="{c['locale_alt']}">
  <meta property="og:image" content="{c['og_image']}">
  <meta property="og:image:type" content="image/png">
  <meta property="og:image:width" content="1200">
  <meta property="og:image:height" content="630">
  <meta property="og:image:alt" content="{html.escape(c['og_alt'])}">
  <meta name="twitter:card" content="summary_large_image">
  <meta name="twitter:title" content="{html.escape(c['title_clean'])}">
  <meta name="twitter:description" content="{html.escape(c['description'])}">
  <meta name="twitter:image" content="{c['og_image']}">
  <meta name="twitter:image:alt" content="{html.escape(c['og_alt'])}">
  <script src="{ab}theme-init.js"></script>
  <link rel="stylesheet" href="{ab}styles.css">
  <script type="application/ld+json">
{build_json_ld(lang)}
  </script>
</head>
<body>
  <a class="skip-link" href="#main">{html.escape(c['skip'])}</a>
  <div class="desk"></div>
  <div class="dark"></div>
  <canvas id="world" aria-hidden="true"></canvas>
  <header class="top">
    <a class="brand" href="{en_href if lang == 'en' else ru_href}">
      <img src="{ab}favicon.svg" alt="" width="34" height="34">
      <span>Ironscribe</span>
    </a>
    <nav class="ribbons" aria-label="{html.escape(c['nav_primary'])}">
      <a href="#tavern">{html.escape(c['nav_story'])}</a>
      <a href="#install">{html.escape(c['nav_install'])}</a>
      <a href="#faq">{html.escape(c['nav_faq'])}</a>
      <a href="{REPO_URL}">{html.escape(c['nav_github'])}</a>
    </nav>
    <nav class="lang" aria-label="{html.escape(c['nav_language'])}">
      <a href="{en_href}" hreflang="en" lang="en"{en_current}>EN</a>
      <a href="{ru_href}" hreflang="ru" lang="ru"{ru_current}>RU</a>
    </nav>
    <button id="theme-toggle" class="medal" type="button" aria-pressed="false" aria-label="{html.escape(c['theme_label'])}" title="{html.escape(c['theme_label'])}"></button>
  </header>

  <main id="main">
    <div class="journey">
      <section class="hero" id="hero">
        <div class="pitch">
          <h1>{html.escape(c['h1'])}</h1>
          <p>{html.escape(c['lead'])}</p>
          <a class="plate" href="#install">{html.escape(c['cta_primary'])}</a>
          <a class="hint" href="#tavern">{html.escape(c['hero_hint'])}</a>
        </div>
      </section>
      <div class="stops">
{stops_html}
      </div>
      <aside class="chat" aria-label="{html.escape(c['chat_label'])}">
        <p class="status" aria-hidden="true">19:42</p>
        <header>
          <img src="{ab}favicon.svg" alt="" width="36" height="36">
          <p><b>{html.escape(c['chat_title'])}</b><span>{html.escape(c['chat_members'])}</span></p>
        </header>
        <div class="log">
          <ol>
{chat_html}
          </ol>
        </div>
        <p class="composer" aria-hidden="true">{html.escape(c['chat_composer'])}</p>
      </aside>
    </div>

    <div class="tome">
      <section class="leaf" id="install">
        <h2>{html.escape(c['install_h2'])}</h2>
        <ol>
{steps_html}
        </ol>
      </section>
      <section class="leaf" id="faq">
        <h2>{html.escape(c['faq_h2'])}</h2>
{faq_html}
          <h3>{"Участники разработки" if lang == "ru" else "Contributors"}</h3>
          <p>{contributors_html}</p>
      </section>
    </div>
  </main>

  <footer class="bottom">
    <div>
      <p>{html.escape(c['footer_note'])}</p>
      <p class="credits">{footer_credits}</p>
    </div>
    <nav aria-label="{html.escape(c['nav_footer'])}">
{footer_links_html}
    </nav>
  </footer>
  <script src="{ab}app.js" defer></script>
</body>
</html>
"""


def render_404() -> str:
    return f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta name="robots" content="noindex">
  <meta http-equiv="Content-Security-Policy" content="{CSP}">
  <meta name="color-scheme" content="dark light">
  <meta id="meta-theme-color" name="theme-color" content="#0b1017">
  <title>Page not found, Ironscribe</title>
  <link rel="icon" href="/ironscribe/favicon.ico" sizes="32x32">
  <link rel="icon" type="image/svg+xml" href="/ironscribe/favicon.svg" sizes="any">
  <script src="/ironscribe/theme-init.js"></script>
  <link rel="stylesheet" href="/ironscribe/styles.css">
</head>
<body>
  <main class="lost">
    <div class="note">
      <h1>This page is torn out</h1>
      <p>There is nothing at this address. <span lang="ru">По этому адресу ничего нет.</span></p>
      <p><a href="/ironscribe/">Ironscribe in English</a><br><a href="/ironscribe/ru/" lang="ru">Ironscribe на русском</a></p>
    </div>
  </main>
</body>
</html>
"""


def render_sitemap() -> str:
    return f"""<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"
        xmlns:xhtml="http://www.w3.org/1999/xhtml">
  <url>
    <loc>{BASE_URL}/</loc>
    <lastmod>{RELEASE_DATE}</lastmod>
    <xhtml:link rel="alternate" hreflang="en" href="{BASE_URL}/"/>
    <xhtml:link rel="alternate" hreflang="ru" href="{BASE_URL}/ru/"/>
    <xhtml:link rel="alternate" hreflang="x-default" href="{BASE_URL}/"/>
  </url>
  <url>
    <loc>{BASE_URL}/ru/</loc>
    <lastmod>{RELEASE_DATE}</lastmod>
    <xhtml:link rel="alternate" hreflang="en" href="{BASE_URL}/"/>
    <xhtml:link rel="alternate" hreflang="ru" href="{BASE_URL}/ru/"/>
    <xhtml:link rel="alternate" hreflang="x-default" href="{BASE_URL}/"/>
  </url>
</urlset>
"""


def render_llms_txt() -> str:
    return f"""# Ironscribe

> Ironscribe is an open-source Telegram bot for asynchronous D&D 5e games by Alexander Goncharov (websanya). Groups can host it on their own server. An AI Dungeon Master narrates scenes while a Rust engine rolls the dice, applies the rules, tracks turns and draws battle maps.

### Disambiguation

Ironscribe is an open-source Rust Telegram bot for tabletop D&D 5e play (`github.com/websanya/ironscribe`), unrelated to commercial transcription services or similarly named fantasy novels. Original idea by Nikita Tarasov (e1ementar); landing design by Dmitrii Kopenkin (kopenkinda); contributors include Nikita Tarasov and Dmitrii Kopenkin.

### Verified facts (v{VERSION}, {RELEASE_DATE})

- Workspace written in Rust with `#![forbid(unsafe_code)]`, dual-licensed MIT or Apache-2.0.
- Storage supports SQLite (WAL + FTS5) and PostgreSQL 19 (JSONB + GIN full-text search).
- Rules engine covers CC-BY-4.0 SRD 5.1 (2014), SRD 5.2 (2024), and Rules-Lite, with a 10-monster SRD bestiary (goblin, skeleton, wolf, bandit, orc, cultist, bugbear, ogre, cult_fanatic, wight), deterministic enemy attacks against hero AC, two-phase bosses with telegraphed save attacks, and JSON character import from Foundry VTT and D&D Beyond that lives in the dnd-rules Rust crate (not yet exposed in Telegram, where players use /join pregens); the gameplay UI is in Russian.
- Hero sheets (`/hero`) include Fighter, Rogue, Cleric, and Wizard signature abilities, spell slots (`●●○`), party Aid and Revive for `0 HP` allies, Inspiration on natural 20 (`2d20kh1`), complications on natural 1, and level 1-3 perks.
- `/new_oneshot` offers three adventure lengths (Oneshot 1 act, Evening 2 acts, Saga 3 acts) with scene tracks (negotiation, chase, heist flashbacks, investigation), faction standing (`-3..+3`), and `/rest` (short vs long rest advancing the threat clock, blocked in combat).
- Tactical maps (`dnd-map`) render pure-Rust PNG grids via `tiny-skia 0.12` with 5e Chebyshev distance, line of sight, cover, and AoE templates.
- Bot API 10.5 powers styled/disabled buttons, ephemeral group `/hero` cards with a share button, non-leaking personal DM secrets with a private DM deep-link fallback, and opt-in `/tags on|off` restoring prior tags after the finale (requires the tag-management permission for the bot).
- Compact single-card turn delivery (`/brief [on|off]`, `SHORT_DELIVERY_ENABLED=true` by default) caps prose length and visible character count, moves oversized roll math into one overflow reply, and stores public turn records in `turn_records` for paginated ephemeral or DM viewing with zero extra LLM calls.
- Freeform replies show stakes before rolling, while preset scene buttons run instant 1-tap Rust CSPRNG checks with a compact roll card, including an urgent boss-telegraph dodge button.
- After two consecutive turns in the same non-combat scene, the game moves the party forward with bridge narration; vote scenes, active multi-step scene tracks, and LLM outage fallbacks are exempt.
- Outside Brutal tone, a single enemy hit cannot drop a full-HP hero straight to 0 HP (the hero stays at 1 HP); hero critical hits and boss phase-2 transitions cancel the enemy counter-attack for that turn.
- Opt-in illustrated scenes (openings and milestones) via `/illustrations [on|off|default]` (up to 4 covers per adventure). `default` is on for `LIVE_ILLUSTRATED_CHAT_IDS` (groups and DMs) and `ILLUSTRATED_CHAT_IDS` (groups only), and off everywhere else. Background AI covers need both `LIVE_ILLUSTRATED_CHAT_IDS` and `LLM_MODEL_IMAGE`; without the model, those chats get reviewed local covers.
- Privacy-safe `ironscribe_play_*` OpenMetrics aggregates track the play funnel, post budget, and photo outcomes without per-user data. Zero-PII `GET /metrics.json` exposes health flags, runtime counters, play funnel totals, and business stats, and flat JSON logs under `target="ironscribe::play"` keep a durable event trail.
- Test chats marked via `TEST_CHAT_IDS` (or `--test-chat-ids`) are flagged `is_test` and excluded from `organic_*` business stats.
- `/start` and `/new_oneshot` offer instant starter buttons that launch a ready-made oneshot with no generation wait; pressing one while a campaign is active redirects to the current scene instead of starting a duplicate.
- In groups, a non-member who replies to an active turn or taps a scene button receives a join card queued for `/cleanup` (45s per-chat cooldown), and paused members see a `/resume` hint.
- Optional Telegram Stars (`XTR` via `/donate`, `/paysupport`, `/terms`, admin `/refund`) and private-DM `/byok` (`XChaCha20-Poly1305` encryption, SSRF guard) ship disabled by default.
- Telegram Group Privacy stays enabled; players act by replying directly to scenes in groups (or in DMs) and see stakes before rolling, or tap a preset scene button for an instant roll. Paused members never stall the turn.

### Non-goals in v{VERSION}

- No Telegram Mini App UI yet.
- No voice-to-text transcription.
- No open-for-all or player-prompted AI image generation in chats (background AI scene covers run only in operator-allowlisted `LIVE_ILLUSTRATED_CHAT_IDS` when `LLM_MODEL_IMAGE` is set, capped at 4 covers per adventure; other chats can enable reviewed local covers via `/illustrations`).
- No hidden GM dice rolls behind a screen (every roll is shown with its breakdown in the chat where the action is declared).
- No non-SRD proprietary D&D content (bundled mechanics follow CC-BY-4.0 SRD 5.1 and 5.2).

## Documentation

- [Project page (English)]({BASE_URL}/): Overview, a sample game told as a group chat, and Docker setup.
- [Project page (Russian)]({BASE_URL}/ru/): Russian overview, commands, and Docker setup.
- [English Markdown mirror]({BASE_URL}/index.md): Plain Markdown mirror of the English landing page.
- [Russian Markdown mirror]({BASE_URL}/ru/index.md): Plain Markdown mirror of the Russian landing page.

## Source and releases

- [GitHub repository]({REPO_URL}): Rust workspace source code, Dockerfile, and Docker Compose profiles.
- [README (English)]({REPO_URL}/blob/main/README.md): Architecture, commands, and quick start in English.
- [README (Russian)]({REPO_URL}/blob/main/README.ru.md): Architecture, commands, and quick start in Russian.
- [Changelog]({REPO_URL}/blob/main/CHANGELOG.md): Release history and version dates.
- [Security policy]({REPO_URL}/blob/main/SECURITY.md): Responsible disclosure and hardening notes.
- [SRD attribution]({REPO_URL}/blob/main/ATTRIBUTION.md): CC-BY-4.0 licensing for SRD 5.1 and 5.2.
"""


def render_md_mirror(lang: str) -> str:
    c = CONTENT[lang]
    version_line = (
        f"Версия {VERSION} от {RELEASE_DATE}. Исходный код в {REPO_URL}."
        if lang == "ru"
        else f"Version {VERSION}, released {RELEASE_DATE}. Source repository at {REPO_URL}."
    )
    lines = [f"# {c['title_clean']}", "", c["lead"], "", version_line, ""]
    for _, title, body in c["stops"]:
        lines.extend([f"## {title}", "", body, ""])
    lines.extend([f"## {c['install_h2']}", ""])
    lines.extend(f"{n}. {step}" for n, step in enumerate(c["install_steps"], 1))
    lines.extend(["", "```bash", c["code_sqlite"], "```", "", f"## {c['faq_h2']}", ""])
    for q, a in c["faqs"]:
        lines.extend([f"### {q}", "", a, ""])
    lines.extend([f"### {'Участники разработки' if lang == 'ru' else 'Contributors'}", "", format_contributors_md(lang), ""])
    lines.extend([footer_credits_md(lang), ""])
    return "\n".join(lines).rstrip() + "\n"


def check_changelog_sync() -> None:
    changelog = (ROOT / "CHANGELOG.md").read_text(encoding="utf-8")
    m = re.search(r"^## \[([^\]]+)\] - (\d{4}-\d{2}-\d{2})", changelog, re.M)
    if not m:
        raise SystemExit("CHANGELOG.md missing top '## [version] - YYYY-MM-DD' heading")
    cl_ver, cl_date = m.group(1), m.group(2)
    if cl_ver != VERSION or cl_date != RELEASE_DATE:
        raise SystemExit(
            f"Version/date mismatch: build-site.py has ({VERSION}, {RELEASE_DATE}), "
            f"CHANGELOG.md has ({cl_ver}, {cl_date})"
        )


def expected_files() -> dict[pathlib.Path, str]:
    return {
        SITE / "index.html": render_page("en"),
        SITE / "ru" / "index.html": render_page("ru"),
        SITE / "404.html": render_404(),
        SITE / "sitemap.xml": render_sitemap(),
        SITE / "llms.txt": render_llms_txt(),
        SITE / "index.md": render_md_mirror("en"),
        SITE / "ru" / "index.md": render_md_mirror("ru"),
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--check", action="store_true", help="Verify generated files without writing")
    args = parser.parse_args()

    check_changelog_sync()
    targets = expected_files()

    if args.check:
        mismatches = []
        for path, content in targets.items():
            if not path.exists() or path.read_text(encoding="utf-8") != content:
                mismatches.append(str(path.relative_to(ROOT)))
        if mismatches:
            print("Out-of-date generated site files:", ", ".join(mismatches), file=sys.stderr)
            return 1
        print("Site check OK: all generated files and CHANGELOG.md are in sync.")
        return 0

    for path, content in targets.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
    print(f"Generated {len(targets)} site files for v{VERSION} ({RELEASE_DATE}).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
