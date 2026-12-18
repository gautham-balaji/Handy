# The voice-rules file

Handy (the handy-voice build) reads an optional file, `voice-rules.json`, that changes which words count as
"send" and "stop listening", and fixes phrases the model keeps mishearing. Without the file, the built-in
defaults apply.

## Where it goes

`voice-rules.json` in Handy's app data folder, next to `settings_store.json` and `history.db`:

- Normal install: `%APPDATA%\com.pais.handy\voice-rules.json`
- Portable install: the portable `Data` folder.

Handy checks the file's modification time and size before each utterance and reads it again only when they
change, so edits apply to the next thing you say, with no restart. The file is only used while voice rules
(`voice_rules_enabled`) or session mode are on.

## Complete example (these are the defaults)

Every key is optional: a missing key keeps its default, and unknown keys are ignored. This file behaves exactly
like having no file at all.

<!-- prettier-ignore -->
```json
{
  "send_phrases": ["send", "send it", "send message", "send that"],
  "send_relaxed": true,
  "send_blocked_prev": [
    "to", "will", "would", "can", "could", "should", "shall", "must", "may", "might", "please", "not", "dont",
    "don't", "didnt", "didn't", "never", "always", "just", "let", "lets", "let's", "gonna", "going", "want",
    "need", "have", "had", "has", "did", "do", "does", "i", "you", "we", "they", "he", "she", "it", "me",
    "us", "them", "who", "the", "a", "an", "my", "your", "this", "that", "and", "then", "also", "or", "but",
    "if", "so", "i'll", "we'll", "you'll", "they'll", "he'll", "she'll", "it'll", "i'd", "we'd", "you'd",
    "they'd", "he'd", "she'd", "i've", "we've", "you've", "they've", "i'm", "we're", "you're", "they're",
    "can't", "cant", "won't", "wont", "shouldn't", "shouldnt", "couldn't", "couldnt", "wouldn't", "wouldnt",
    "doesn't", "doesnt", "haven't", "havent", "hasn't", "hadn't", "isn't", "aren't", "wasn't", "weren't",
    "ain't", "gotta", "wanna", "lemme", "really", "probably", "already", "still", "only", "actually", "maybe",
    "perhaps", "usually", "often", "sometimes", "finally", "simply", "definitely", "certainly", "ever",
    "click", "clicks", "clicked", "clicking", "hit", "hits", "hitting", "press", "presses", "pressed",
    "pressing", "tap", "taps", "tapped", "tapping", "button", "says", "said", "say", "called", "named",
    "word", "label"
  ],
  "send_final_aliases": ["send", "sent"],
  "send_exact_aliases": ["send", "sent", "sending"],
  "stop_phrases": ["stop listening"],
  "replacements": []
}
```

## What each key does

All matching ignores case. "Send" means: remove the phrase, paste the rest, then press the submit key.

<!-- prettier-ignore -->
| Key | Type | Meaning |
| --- | --- | --- |
| `send_phrases` | list of strings | Phrases that send when they **end** the utterance. Always after a sentence break ("Sounds good. Send."); multi-word phrases also after a comma ("Thanks, send it."). |
| `send_relaxed` | true / false | Also accept a `send_phrases` entry at the end with **no** punctuation before it ("Sounds good send"), unless the word just before it is in `send_blocked_prev`. `false` restores the strict rule above. |
| `send_blocked_prev` | list of strings | Lowercase words that, right before a send phrase, mean it is ordinary speech for the relaxed rule: "I need **to** send", "Did **you** send it", "**Please** send it", "We **can't** send", "**Click** send". Punctuation around the word is ignored, and a curly apostrophe counts as a straight one. |
| `send_final_aliases` | list of strings | Words that send as their own final sentence, like "send" does: "Sounds good. Sent." Not after a comma ("..., sent." stays text). |
| `send_exact_aliases` | list of strings | Words that send only when they are the **whole** utterance (ignoring spaces and trailing punctuation): a lone "Sent." is a misheard "send". Never used inside longer speech. The defaults are only forms of "send"; see the next section before adding others. |
| `stop_phrases` | list of strings | Phrases that end a hands-free session, as the whole utterance or after a sentence break or comma ("Thanks. Stop listening."). Heard in session mode even when voice rules are off. |
| `replacements` | list of `{"from": "...", "to": "..."}` | Whole-phrase corrections applied first, in order, before any command is looked for. `from` matches case-insensitively and never inside a longer word. Only while voice rules are on. |

### If your recognizer keeps mishearing a lone "send"

Parakeet sometimes hears a lone "send" as "Seven.", "Sin." or "Sand." These are not default aliases, because in
session mode a pause of 1200 ms makes the end of a sentence its own utterance: "Let's meet at... seven." would
then send. If you see these misses (see the tuning checklist below) and accept that risk, add the words back:

```json
{
  "send_exact_aliases": ["send", "sent", "sending", "seven", "7"]
}
```

The risk: any utterance that is only "seven" or "7", such as an answer in a chat or the tail of a sentence after
a pause, then pastes nothing and presses Enter. Add only words you rarely say on their own.

### Replacements example

```json
{
  "replacements": [
    { "from": "gautam", "to": "Gautham" },
    { "from": "stop listing", "to": "stop listening" }
  ]
}
```

The second entry shows that replacements run before the commands: "Thanks. Stop listing." then ends the
session. A replacement changes only what is pasted; Handy's history keeps the raw transcript.

## Tuning checklist

1. Run `python voice\scripts\history_peek.py --last 300` from the root of this repository. It reads a
   temporary copy of Handy's history and prints recent utterances with a send-like ending, short utterances
   and to/two hits.
2. In section A ("send-like tails"), find the utterances where you meant "send" but Enter was not pressed.
   History keeps the raw transcript, so you see exactly what the recognizer heard.
3. Add a misheard word to the file **only if it is not an ordinary word you dictate**. "sent" or "sending" on
   its own is safe; "seven", "sand" or "cent" are risky (see the section on mishearing a lone "send"). To
   stop a word from blocking a send, remove it from your copy of `send_blocked_prev`; to stop a false send,
   add the word before "send" to it.
4. Turn on debug logging and watch for `send_candidate_rejected` lines:
   - `reason=prev_blocked`: the relaxed rule saw a send phrase but the word before it is in
     `send_blocked_prev`. Frequent ones for sends you meant suggest a blocklist word you use before "send".
   - `reason=no_break`: a sentence break (or comma) was missing, as in "..., sent." Saying "send" (not
     "sent") or pausing before it usually helps.
   - `reason=not_alone`: an exact-only alias ended a longer sentence; this is expected and needs no change.
5. Change one thing at a time, dictate for a day, and run the peek again.

## Mistakes in the file

If the file is not valid JSON, or a key has the wrong type (for example `"send_relaxed": "yes"`), Handy logs
one warning with the error (and its line and column, never the file's contents) and uses the defaults until
the file changes.

## Restoring the defaults

Delete `voice-rules.json` (or rename it). The next utterance uses the built-in defaults.

## Notes

- The standalone `voice-rules` hook program (`voice/rules-engine/src/bin`) does not read this file; it always uses
  the defaults.
- With debug logging on, an utterance that ends in a "send"-like word but does not send logs one line,
  `send_candidate_rejected reason=<code>`, with a reason code only, never your words: `prev_blocked` (the
  word before the phrase is in `send_blocked_prev`), `no_break` (a sentence break or comma is needed),
  `not_alone` (a `send_exact_aliases` word ended longer speech). It helps tune the lists above.
