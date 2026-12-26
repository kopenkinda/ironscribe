# Ironscribe, a Telegram bot for D&D 5e with an AI Dungeon Master

An AI Dungeon Master runs the story in Russian, and code rolls the dice. Everyone takes a turn when they have time.

Version 0.18.0, released 2026-12-26. Source repository at https://github.com/websanya/ironscribe.

## Talk all you like. The bot waits.

Chat and plan as usual. When you're ready to act, reply to the DM's latest scene with what your character does.

## Know the risk before you roll

You see the check, the DC and what happens if you fail. Tap Risk it and code rolls the d20, or Play it safe when a safer path exists. Freeform replies show stakes first; preset scene buttons roll instantly in one tap.

## At a fork, the party votes

Whoever is around decides, so nobody holds up the party. Torin wants the passage, Bran wants the bridge. Break the tie in the chat.

## Busy friends don't stop the story

A turn usually stays open for 12 hours and closes early if everyone acts. Miss one and there's no penalty. Send /summary to catch up.

## Enemies roll against your AC

The Rust engine rolls enemy attacks against your AC and tracks HP. If your own roll falls a point or two short, it still works, at a cost.

## Not every ending is kind

When you generate an adventure, choose Classic, Grim or Brutal. Darker modes raise the chance of a grim twist, and Brutal makes 0 HP deadly.

## Set up your table

1. Create a bot with @BotFather. Leave Group Privacy on.
2. Choose a model that supports tool calling. Get an API key from OpenRouter, Google AI Studio or OpenAI.
3. Copy `.env.example` to `.env`. Set the bot token, API URL, API key and model name. Clear `LLM_MODEL_ROUTER` unless you use OpenRouter. Then start the bot.
4. Add the bot to your group. Send `/new_oneshot` and a theme for your own story, or `/new_oneshot starter` to play this one.

```bash
git clone https://github.com/websanya/ironscribe.git
cd ironscribe
cp .env.example .env
# Set TELEGRAM_BOT_TOKEN, LLM_BASE_URL, LLM_API_KEY, LLM_MODEL_DM
docker compose --profile sqlite up -d
```

## Before the first roll

### Can we play in English?

Games and menus are in Russian only. The chat here is translated into English.

### Will the bot treat normal chat as actions?

No. Leave Group Privacy on and talk as usual. To take your turn, reply to the DM's latest scene.

### Can the AI fudge a roll?

No. The Rust engine rolls the dice and shows the result with your modifiers in the chat.

### Can I bring my own character?

You can't upload a character sheet in Telegram. Send /join to pick a fighter, rogue, cleric or wizard. Use /rename to change your character's name.

### What does it cost?

Ironscribe is free and open source. You cover hosting and any fees your model provider charges.

### Contributors

[Nikita Tarasov](https://github.com/e1ementar) and [Dmitrii Kopenkin](https://github.com/kopenkinda)

Idea by [Nikita Tarasov](https://github.com/e1ementar). Design by [Dmitrii Kopenkin](https://github.com/kopenkinda).
