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
(`voice_rules_enabled`), session mode or Jarvis commands are on.

The `standby_*` keys are for hands-free standby, which is off by default and still being tested. They only do
something while it is on, but a mistake in one always counts (see "Mistakes in the file").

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
  "replacements": [],
  "jarvis_wake_phrases": ["jarvis", "hey jarvis", "hi jarvis", "okay jarvis", "ok jarvis", "yo jarvis",
                          "what's up jarvis", "whats up jarvis"],
  "jarvis_name_aliases": [],
  "jarvis_polite_words": ["please"],
  "jarvis_arm_seconds": 4,
  "jarvis_unmatched": "swallow",
  "jarvis_swallow_max_words": 4,
  "jarvis_commands": {
    "scroll_down": ["scroll down"],
    "scroll_down_little": ["scroll down a little", "scroll down a bit"],
    "scroll_down_lot": ["scroll down a lot"],
    "scroll_up": ["scroll up"],
    "scroll_up_little": ["scroll up a little", "scroll up a bit"],
    "scroll_up_lot": ["scroll up a lot"],
    "new_tab": ["new tab", "open a new tab", "open new tab"],
    "close_tab": ["close tab", "close this tab", "close the tab"],
    "switch_window": ["switch window", "switch windows", "other window"],
    "stop": ["stop", "cancel"]
  },
  "jarvis_press_words": ["press", "hit"],
  "jarvis_keys": {
    "enter": ["enter", "return"], "escape": ["escape", "esc"], "tab": ["tab"], "space": ["space"],
    "backspace": ["backspace"], "delete": ["delete"], "up": ["up", "up arrow", "arrow up"],
    "down": ["down", "down arrow", "arrow down"], "left": ["left", "left arrow", "arrow left"],
    "right": ["right", "right arrow", "arrow right"], "home": ["home"], "end": ["end"],
    "page_up": ["page up"], "page_down": ["page down"]
  },
  "jarvis_scroll_notches": {"little": 2, "normal": 5, "lot": 15},
  "jarvis_rate_limit": {"per_minute": 30, "same_action_per_10s": 6, "scroll_per_10s": 10},
  "jarvis_confirm_timeout_ms": 5000,
  "jarvis_confirm_words": ["yes", "confirm", "do it"],
  "standby_start_phrases": ["hey jarvis", "jarvis start listening", "hey jarvis start listening"],
  "standby_pause_phrases": ["jarvis stop listening", "hey jarvis stop listening"],
  "standby_commands": ["scroll_down", "scroll_down_little", "scroll_down_lot", "scroll_up", "scroll_up_little",
                       "scroll_up_lot", "switch_window", "stop"],
  "standby_keys": ["up", "down", "left", "right", "page_up", "page_down", "home", "end"],
  "standby_silence_ms": 800,
  "standby_min_speech_ms": 300,
  "standby_max_utterance_ms": 4500,
  "standby_max_transcriptions_per_min": 20,
  "standby_backoff_s": 60,
  "standby_pause_on_battery": false,
  "standby_pause_when_mic_busy": true,
  "standby_pause_fullscreen": true,
  "standby_max_hours": 0,
  "standby_session_send": false,
  "standby_session_idle_timeout_s": 300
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

## Jarvis voice commands

An utterance that starts with a wake phrase and is followed by one known command controls the computer instead
of being pasted: "Jarvis, scroll down", "Hey Jarvis, new tab", "Jarvis press enter please". The `jarvis_*` keys
set the words. They change nothing unless Handy's own Jarvis setting (`jarvis_enabled`, off by default) is on:
the file can change the phrases, but it can never turn commands on.

How an utterance is read:

- Case and punctuation do not matter, and a curly apostrophe counts as a straight one: "Hey, Jarvis. Scroll
  down!" is `hey jarvis scroll down`. Words must match exactly; there is no fuzzy matching.
- A command is the **whole** utterance. "I told Jarvis about the trip" and "Sounds good. Jarvis new tab." are
  pasted as text.
- One trailing `jarvis_polite_words` entry is dropped ("Jarvis, new tab, please").
- A wake phrase alone ("Jarvis.") pastes nothing and arms the next utterance for `jarvis_arm_seconds`: that one
  is then a command without the wake phrase ("Jarvis." ... "Scroll down.").
- A wake phrase followed by words that match no command: with `"jarvis_unmatched": "swallow"`, up to
  `jarvis_swallow_max_words` words paste nothing (with an error beep), and longer ones are pasted as normal
  text ("Jarvis is my favourite character in films"). With `"paste"`, they are always pasted.
- In a hands-free session, a trailing "stop listening" still ends the session: "Jarvis scroll down. Stop
  listening." scrolls, then stops. "Jarvis, stop listening" ends the session; it pastes nothing and does not
  arm.
- "Jarvis stop" or "Jarvis cancel" releases any held keys and cancels a pending confirmation. It does not end
  the session.

<!-- prettier-ignore -->
| Key | Type | Meaning |
| --- | --- | --- |
| `jarvis_wake_phrases` | list of strings | Phrases that start a command. In them, the word `jarvis` also matches every `jarvis_name_aliases` entry. The longest one that fits wins. |
| `jarvis_name_aliases` | list of strings | Other spellings of "jarvis" your recognizer produces, such as "jervis". Empty by default; add one only if it is not a word or name you dictate. |
| `jarvis_polite_words` | list of strings | Words dropped once from the end of a command. |
| `jarvis_arm_seconds` | whole number, 0 to 60 | How long a wake phrase alone arms the next utterance. |
| `jarvis_unmatched` | `"swallow"` or `"paste"` | What happens to a wake phrase followed by words that match no command (above). |
| `jarvis_swallow_max_words` | whole number, 0 to 20 | The most unmatched words that are swallowed; longer remainders are pasted as text. |
| `jarvis_commands` | object of phrase lists | The command table. The names are fixed: `scroll_down`, `scroll_down_little`, `scroll_down_lot`, `scroll_up`, `scroll_up_little`, `scroll_up_lot`, `new_tab`, `close_tab`, `switch_window`, `stop`. The object replaces the whole table: a command you leave out is turned off. |
| `jarvis_press_words` | list of strings | Words that start "press &lt;key&gt;". |
| `jarvis_keys` | object of phrase lists | Spoken key names. The names are fixed: `enter`, `escape`, `tab`, `space`, `backspace`, `delete`, `up`, `down`, `left`, `right`, `home`, `end`, `page_up`, `page_down`. Like `jarvis_commands`, it replaces the whole table. |
| `jarvis_scroll_notches` | object of whole numbers, 1 to 100 | Mouse-wheel notches for `little`, `normal` and `lot`. A name you leave out keeps its default. |
| `jarvis_rate_limit` | object of whole numbers, 1 to 1000 | At most `per_minute` commands a minute, `same_action_per_10s` of the same command in 10 seconds, and `scroll_per_10s` scrolls (all six scroll commands together) in 10 seconds. A name you leave out keeps its default. |
| `jarvis_confirm_timeout_ms`, `jarvis_confirm_words` | whole number, 0 to 60000; list of strings | For confirmed actions, planned for a later version; not used yet. |

### Jarvis examples

Add a spelling of "jarvis" that your recognizer produces, and an extra phrase for a new tab. Because
`jarvis_commands` replaces the whole table, this file turns off every command except new tab and stop:

```json
{
  "jarvis_name_aliases": ["jervis"],
  "jarvis_commands": {
    "new_tab": ["new tab", "fresh tab"],
    "stop": ["stop", "cancel"]
  }
}
```

Turn off the swallowing, so that anything that is not a command is pasted:

```json
{
  "jarvis_unmatched": "paste"
}
```

## Hands-free standby (still being tested)

In standby, Handy listens for "Hey Jarvis" while nobody is dictating. The file can change its phrases and limits,
but it can never turn standby on. With Handy closed, `voice-rules.ps1 -Standby -On` does that.

How an utterance is read in standby:

- A `standby_start_phrases` entry ("Hey Jarvis") starts a dictation session, and a `standby_pause_phrases` entry
  ("Jarvis, stop listening") pauses standby. Each must be the **whole** utterance, apart from one trailing
  `jarvis_polite_words` entry. As in a wake phrase, the word `jarvis` also matches every `jarvis_name_aliases`
  entry.
- "Jarvis" alone arms the next utterance, and "Jarvis, scroll down" runs at once if `standby_commands` allows it.
  These use the `jarvis_*` words above and need Handy's Jarvis setting to be on.
- Everything else is discarded: never pasted and never saved.

<!-- prettier-ignore -->
| Key | Type | Meaning |
| --- | --- | --- |
| `standby_start_phrases` | list of strings | Phrases that start a session. An empty list turns voice starts off. |
| `standby_pause_phrases` | list of strings | Phrases that pause standby. A phrase cannot be in both lists. |
| `standby_commands` | list of command names | Commands that may run directly in standby, by their `jarvis_commands` names. Inside a session every command still works. |
| `standby_keys` | list of key names | Keys "Jarvis, press ..." may send directly in standby, by their `jarvis_keys` names. |
| `standby_silence_ms` | whole number, 500 to 5000 | Silence that ends an utterance in standby. |
| `standby_min_speech_ms` | whole number, 0 to 1000 | Sounds with less voice than this are ignored (clicks, coughs). |
| `standby_max_utterance_ms` | whole number, 1000 to 15000 | Longer speech is dropped without being transcribed. Raise it if you add long phrases. |
| `standby_max_transcriptions_per_min` | whole number, 1 to 60 | The most utterances transcribed in a minute. |
| `standby_backoff_s` | whole number, 1 to 600 | How long standby ignores speech once that limit is reached. It doubles each time, up to 600. |
| `standby_pause_on_battery` | true / false | Pause standby while the laptop runs on battery (Windows). |
| `standby_pause_when_mic_busy` | true / false | Pause standby while another app records from the default microphone, such as a call (Windows). |
| `standby_pause_fullscreen` | true / false | Pause standby during fullscreen games and presentations (Windows). |
| `standby_max_hours` | whole number, 0 to 168 | Pause standby after this many hours with no wake and no voice command, until you resume it from the tray; 0 is off. |
| `standby_session_send` | true / false | Allow Enter after a paste in sessions started by voice: the "send" phrases and Handy's auto-submit setting. |
| `standby_session_idle_timeout_s` | whole number, 0 to 86400 | End a session started by voice after this long with no speech; 0 is off. |

Standby also pauses while the computer is locked, for a moment after it wakes from sleep, and while the microphone
does not work. These have no key. An automatic pause starts 5 to 10 seconds after its cause, without a sound unless
the microphone failed. When the cause is gone, standby resumes by itself with a rising tone. A pause you made
yourself, by voice or from the tray, lasts until you resume from the tray.

### Standby example

Also start a session with a bare "start listening", and allow new tabs directly from standby. Lists replace their
defaults, so the default entries are repeated:

```json
{
  "standby_start_phrases": [
    "hey jarvis",
    "jarvis start listening",
    "hey jarvis start listening",
    "start listening"
  ],
  "standby_commands": [
    "scroll_down",
    "scroll_down_little",
    "scroll_down_lot",
    "scroll_up",
    "scroll_up_little",
    "scroll_up_lot",
    "new_tab",
    "switch_window",
    "stop"
  ]
}
```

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
the file changes. The same happens for a command or key name that does not exist, a number out of range, one
phrase listed for two different commands (or two different keys), or one phrase in both
`standby_start_phrases` and `standby_pause_phrases`. Empty phrases, or phrases that are only punctuation, are
ignored.

## Restoring the defaults

Delete `voice-rules.json` (or rename it). The next utterance uses the built-in defaults.

## Notes

- The standalone `voice-rules` hook program (`voice/rules-engine/src/bin`) does not read this file; it always uses
  the defaults.
- With debug logging on, an utterance that ends in a "send"-like word but does not send logs one line,
  `send_candidate_rejected reason=<code>`, with a reason code only, never your words: `prev_blocked` (the
  word before the phrase is in `send_blocked_prev`), `no_break` (a sentence break or comma is needed),
  `not_alone` (a `send_exact_aliases` word ended longer speech). It helps tune the lists above.
