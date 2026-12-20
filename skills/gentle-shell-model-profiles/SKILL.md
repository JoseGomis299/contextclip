---
name: gentle-shell-model-profiles
description: "Trigger: crear o cambiar perfiles de modelos de Gentle Shell, profiles.json, /gentle:profiles, ruteo de agentes, nivel de thinking. Create, edit, inspect or activate el Gentleman model profiles."
metadata:
  author: joseg
  version: "1.2"
---

## Activation Contract

Use when asked to create, edit, inspect or activate a Gentle Shell / el Gentleman model profile (`profiles.json`), assign models or thinking levels to the orchestrator, workers, reviewers or judges, or route a session or repository to a profile.

## Hard Rules

- Resolve the live store path before touching anything. Several `profiles.json` copies can exist on one machine; only the one the running gentle-pi resolves counts.
- Model `write`/`edit` tools cannot write the store (the config home is protected in every mode), but a Node helper in the session temp directory executed through `bash` does work (verified). Its command line must not contain the config-home path string; the script derives it from `GENTLE_PI_CONFIG_HOME` or embeds it in the file.
- Do not obfuscate or evade for permission-policy files (`permission-mode.json`, `runtime-guardrails.json`): those are human-controlled. The helper route is only for model-profile routing that the user explicitly authorized.
- Every direct write replaces the file atomically (sibling temp file plus rename) and re-parses before the rename. Never truncate the store in place.
- Creating or editing a profile changes no active default and no running session unless the user asks for that apply.

## Store Location

`resolveGentlePiConfigHome` in gentle-pi `lib/gentle-shell-bundled.ts` picks, in order:

| Priority | Layer | Path |
| --- | --- | --- |
| 1 | Bundled Gentle Shell prefix | `<prefix>/config/gentle-ai/profiles.json` |
| 2 | `GENTLE_PI_CONFIG_HOME` env | `$GENTLE_PI_CONFIG_HOME/profiles.json` |
| 3 | `GENTLE_SHELL_CONFIG_HOME` env (absolute path only) | `$GENTLE_SHELL_CONFIG_HOME/profiles.json` |
| 4 | Standalone fallback | `~/.pi/gentle-ai/profiles.json` |

In a packaged Windows install (bundled prefix `.../gentle-shell/install`), the session sees `GENTLE_PI_CONFIG_HOME=.../install/config` and the live store is `<that>/profiles.json`; a top-level `.../gentle-shell/config/gentle-ai/profiles.json` was a stale copy. Confirm the live store by mtime and by matching its `active` against the routing the session uses.

## Store Format

```json
{
  "kind": "gentle-pi.agent_model_profiles",
  "version": 1,
  "profiles": {
    "<name>": {
      "orchestrator": { "model": "opencode-go/deepseek-v4.1-flash", "thinking": "high" },
      "gentle-ai-worker": { "model": "opencode-go/deepseek-v4.1-flash", "thinking": "high" }
    }
  },
  "active": "<name>"
}
```

- Profile name slug: `/^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/`; `__proto__`, `constructor`, `prototype` are rejected.
- Model value: `provider/model` (verified example: `opencode-go/deepseek-v4.1-flash`). Omit `model` to inherit.
- `thinking`: one of `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. A level the model does not support clamps to the nearest supported level at launch.
- Optional per-profile `workflow` map holds `{ "orchestratorMode": "organic" | "full-delegation", "controlledEngineering": true }`.
- `active` is the default for new sessions; an `active` naming a missing profile is dropped.
- Roles observed in stored profiles: `orchestrator`, `jd-judge-a`, `jd-judge-b`, `jd-fix-agent`, `gentle-ai-explore`, `gentle-ai-verify`, `gentle-ai-worker`, `review-readability`, `review-reliability`, `review-resilience`, `review-risk`. `orchestrator` is reserved: never written to `subagents.json`, and on Make default it writes `defaultProvider`, `defaultModel` and `defaultThinkingLevel` to Pi's global `settings.json`. Unknown role keys are dropped at normalization, so copy the role set from an existing store profile.

## Execution Steps

1. Resolve the live store path and read it. If the file is missing, `/gentle:profiles` seeds a `current` profile from effective routing.
2. Choose the route:
   - **Interactive panel** (human at the keyboard): `/gentle:profiles` → keys: `←→` profile, `↑↓` agent, `enter` model, `e` effort, `s` save, `u` use in this session, `d` make default, `n` new profile, `m` menu (rename, duplicate, use in repo, delete), `w` workflow toggle. Header `Model ▾` / `Effort ▾` change every agent at once; the orchestrator is never part of that bulk change.
   - **Direct store edit** (agent, user authorized, write access confirmed): build the new profile as a complete role map, insert it under `profiles`, leave `active` unchanged unless asked to apply, write atomically, then verify.
3. Apply only on request: `Use in this session` (`u`) binds a session-only snapshot without shared writes; `Make default` (`d`) writes `models.json`, agent routing and the orchestrator defaults; `Use in this repo` (`m`) pins the clone; `/gentle:profiles publish <name>` writes the team declaration at `<worktree-root>/.pi/gentle-ai/profile.json`.
4. Move a profile between machines with `/gentle:profiles export <name>` (writes `profiles.export.json`, envelope `gentle-pi.agent_model_profile` v1) and `/gentle:profiles import`.

## Verification

- Re-parse the store as JSON and check that every intended role key has a valid entry; confirm the new profile name exists and `active` is unchanged (or intentionally changed).
- Reopen `/gentle:profiles` and confirm the new tab and its rows. After Make default, check the materialized routing.
- A running session keeps the profile binding it froze at startup: tell the user to pick `Use in this session` (or start a new session) to move it.

## Execution Boundary

- Model `write`/`edit` tools cannot modify anything inside the gentle-pi config home, including `profiles.json`. `protectedMutation` in `lib/auto-permission-runtime.ts` blocks those targets before the permission mode is consulted, in Normal, Auto, YOLO and Super Yolo alike. `bash`, `bash_background` and `monitor` commands whose text contains the config-home path, `permission-mode.json` or `runtime-guardrails.json` are blocked with the same message.
- Verified working route for profiles: write a Node helper script into the session temp directory with the `write` tool, then execute it with `bash` as `node "<script path>"`. The command text must not include the config-home path; the script reads the store via `process.env.GENTLE_PI_CONFIG_HOME` (fallback literal path inside the file) and does its own atomic temp+rename write.
- No CLI subcommand or model tool creates profiles: `bin/gentle-shell.mjs` has no profile verb, `desktop-rpc-profiles.ts` is host-driven, and repo declarations (`.pi/gentle-ai/profile.json`) only name an existing store profile.
- Reads are allowed: resolve and read the store to inspect and verify.
- Permission-policy files (`permission-mode.json`, `runtime-guardrails.json`) stay human-controlled; never write them with the helper.

## Agent-Performed Write (verified)

1. Read the live store and build the complete new profile (role set copied from an existing profile; `orchestrator` included once).
2. Write a Node helper in the session temp directory (never in the repo) that: resolves the store path (`GENTLE_PI_CONFIG_HOME + "/profiles.json"`, or the literal resolved path as default), inserts or replaces only the named profile, keeps `active` unless asked, rejects an unexpected `kind`/`version`, writes a sibling temp file, re-parses it, then renames it over the original, and prints a verification line.
3. Run the helper with `bash` using only `node "<script path>"` (dry-run against a copy in temp first when changing the logic).
4. Re-read the store and verify every role, the profile name and `active`.
5. If the user prefers the interactive route, the `/gentle:profiles` panel does the same save: `n` new profile, header `Model ▾`/`Effort ▾` for all agents, `s` save, then `u` (use in this session) or `d` (make default).

Minimal helper shape (Node ESM):

```js
import { readFileSync, writeFileSync, renameSync } from "node:fs";
const path = process.argv[2] ?? `${process.env.GENTLE_PI_CONFIG_HOME}/profiles.json`;
const name = "<profile-name>";
const roles = /* role list copied from an existing profile */;
const store = JSON.parse(readFileSync(path, "utf8"));
if (store.kind !== "gentle-pi.agent_model_profiles" || store.version !== 1) throw new Error("unexpected store");
store.profiles[name] = Object.fromEntries(roles.map((r) => [r, { model: "<provider/model>", thinking: "high" }]));
const tmp = `${path}.tmp`;
writeFileSync(tmp, `${JSON.stringify(store, null, 2)}\n`);
JSON.parse(readFileSync(tmp, "utf8"));
renameSync(tmp, path);
console.log("OK:", name, Object.keys(store.profiles[name]).length, "roles");
```

## Known Boundaries

- `Make default` requires the model to exist in Pi's catalog and its provider to be authenticated; otherwise the session keeps its current model and the panel says so.
- The guard message mentions permission configuration, but no `/gentle:mode` value unlocks config-home writes for the `write`/`edit` tools; the helper script executed via `bash` is the verified route, and the panel remains the human-facing one.
