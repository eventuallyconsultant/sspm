# Review — sspm

Scope : qualité globale du code, avec un focus sur les **perfs du routage de la console**
(chemin : sortie des processus → tâches reader → channel → `drain_output` → buffers → rendu UI).

Références citées sous la forme `fichier:ligne`.

---

## 🔴 P0 — Perfs du routage console (les vrais coûts)

### 1. Re-parse ANSI de tout le buffer à chaque frame
**Où** : `src/ui.rs:71-72` (mode frozen) et `src/ui.rs:79-80` (mode live)

À chaque frame (~60 fps, `src/main.rs:53`), on reconstruit une grosse `String` avec
`buf.iter()...join("\n")` (jusqu'à `MAX_OUTPUT_LINES = 1000` lignes, `src/app.rs:7`) puis on
re-parse la totalité avec `ansi_to_tui::into_text()`. Donc même quand **rien n'a changé**, on
paye O(taille du buffer) en allocations + parsing à 60 fps. Avec 1000 lignes × ~80 chars :
~80 Ko copiés + re-parsés 60 fois par seconde, par process sélectionné.

**Suggestion** : mettre en cache le résultat parsé. Garder un compteur de version sur chaque
buffer (`output_buffers: HashMap<String, (u64, VecDeque<String>, Option<Vec<Line<'static>>>)`)
et ne re-joindre/re-parser que si la version a changé depuis le dernier rendu. Variante plus
propre : parser **à l'ingestion** (dans `drain_output`, `src/app.rs:191`) et stocker des
`Line<'static>` directement — le rendu devient alors quasi gratuit.

**Impact** : élimine le coût dominant du routage console ; CPU idle repasse à ~0 quand aucun
process ne produit de sortie.

### 2. Boucle principale à 60 fps fixe + drain illimité par frame
**Où** : `src/main.rs:50-61` et `src/app.rs:192`

- `event::poll(Duration::from_millis(16))` (`src/main.rs:61`) bloque 16 ms à chaque tour et
  force un `terminal.draw` inconditionnel (`src/main.rs:53`) même quand il ne se passe rien.
- `drain_output` fait `while let Ok(msg) = self.output_rx.try_recv()` (`src/app.rs:192`) :
  **sans limite par frame**. Un process qui flood (ex. `yes`) sur un channel unbounded peut
  garder la boucle infiniment non vide → freeze de l'UI (starvation du rendu).

**Suggestion** :
- Côté drain : limiter à N messages par frame (ex. 256 lignes), le reste est repris au tour
  suivant. Optionnel : si le channel déborde, compter les lignes larguées et insérer une
  ligne `… N lines dropped …`.
- Côté boucle : remplacer le poll fixe par un `tokio::select!` entre `output_rx.recv()` et
  le stream d'events crossterm (`crossterm::event::EventStream`, feature `event-stream`) +
  un tick périodique (ex. 100–250 ms) pour les `try_wait`/`is_group_alive`. On redraw alors
  **uniquement quand quelque chose a changé** (flag `dirty`) : latence d'affichage quasi
  nulle (plus de délai de 16 ms) et CPU à ~0 en idle.

**Impact** : UI réactive même sous flood, plus de freeze, plus de conso CPU inutile en idle.

### 3. Une `String` allouée par ligne de sortie
**Où** : `src/process.rs:36` et `src/process.rs:49`

Chaque ligne de stdout/stderr alloue `OutputLine { process_key: key_clone.clone(), line }`
→ un `String` neuf pour la clé **par ligne**, plus le `String` de la ligne elle-même, plus
un message de channel par ligne (un wakeup potentiel à chaque fois).

**Suggestion** : remplacer `process_key: String` par un `Arc<str>` (ou mieux : un index `u32`
dans `app.processes`) ; batcher les lignes en `Vec<String>` par envoi pour réduire le nombre
de messages. Côté canal, un channel **borné** (ex. 4096) avec `try_send` + compteur de drops
évite aussi que la mémoire ne gonfle entre deux frames sous flood.

**Impact** : moins d'allocations et de hash lookups (`output_buffers` est indexé par
`String`, re-hashé à chaque `drain` — `src/app.rs:193`) dans la boucle chaude.

---

## 🟡 P1 — Perfs secondaires et dette de la boucle de rendu

### 4. Snapshot "frozen" cloné en entier à chaque changement de sélection
**Où** : `src/app.rs:152` (`refresh_frozen_log`) et `src/app.rs:175` (`toggle_freeze`)

`buf.iter().cloned().collect()` clone jusqu'à 1000 `String` à chaque `move_up`/`move_down`
quand frozen, puis le snapshot est **re-joint et re-parsé à chaque frame** (`src/ui.rs:71-72`)
alors qu'il ne change jamais.

**Suggestion** : stocker le snapshot parsé (`Vec<Line<'static>>` ou `Arc<Vec<String>>`) une
seule fois au moment du freeze ; ne cloner que si le buffer a changé.

### 5. Appels syscall à chaque frame pour les process en `Stopping`
**Où** : `src/app.rs:239` (`is_group_alive` → `libc::kill(-pid, 0)`, `src/process.rs:82`) et
`src/app.rs:203` (`try_wait`)

Un `kill(2)` par frame et par process en Stopping (60 fps) — inutilement fréquent.
**Suggestion** : espacer ces polls (toutes les ~100 ms via un `Instant` ou un compteur de
frames). `try_wait` (waitpid WNOHANG) est moins cher mais peut suivre le même rythme.

### 6. Reconstruction des `ListItem` et recherche linéaire à chaque frame
**Où** : `src/ui.rs:38-67` (items recréés à chaque draw), `src/ui.rs:68`
(`app.processes.iter().find(|e| e.key == key)` → O(n) par frame pour le titre)

**Suggestion** : `app.processes.get(app.selected)` directement (la sélection est un index) ;
mettre en cache les items de la liste et ne les régénérer que quand un statut change
(dirty flag, cf. point 2).

### 7. Redraw inconditionnel
**Où** : `src/main.rs:53`

Ratatui fait déjà un diff de buffers, mais la closure `ui::draw` tourne quand même à chaque
frame (et déclenche les points 1 et 6). Un flag `dirty` (setté par `drain_output`, les
inputs, les changements d'état) permettrait de ne dessiner que quand nécessaire.

---

## 🟢 P2 — Robustesse / qualité de code

- **Guard RAII pour le terminal** (`src/main.rs:36-47`) : si `run_loop` panique, le terminal
  reste en raw mode / alternate screen cassé. Un struct `TerminalGuard` avec `Drop` qui
  restaure tout garantirait le cleanup.
- **`Err(_) => {}` sur `try_wait`** (`src/app.rs:203` -> branche ~`src/app.rs:228`) : une
  erreur persistante laisse le process bloqué en `Running` forever, ce qui bloque aussi la
  sortie (`all_stopped`, `src/app.rs:283`). Passer l'entrée en `Failed` au lieu d'ignorer.
- **`child.id().expect(...)`** (`src/process.rs:54`) : panic possible en théorie ; propager
  l'erreur `io::Result`.
- **`is_group_alive`** (`src/process.rs:82-84`) : `kill(-pid, 0) == 0` renvoie aussi `false`
  sur `EPERM` (faux négatif) et peut viser un pgid recyclé après la mort du groupe.
  Vérifier `errno == ESRCH` plutôt que `== 0`, et idéalement valider via `/proc/<pid>/stat`.
- **Scrollbar de la liste affichée dès 2 process** (`src/ui.rs:46`) : inutile quand tout
  tient à l'écran ; conditionner à la hauteur réelle.
- **Doublon de match sur `Char('c')`** (`src/main.rs:65` vs `src/main.rs:83`) : fonctionne
  (le `Ctrl+C` est matché en premier) mais fragile à la lecture ; un commentaire ou un
  réordonnancement explicite aiderait.
- **Pas de gestion explicite de `Event::Resize`** : ratatui s'en charge au prochain draw,
  mais un `terminal.clear()`/`draw` immédiat sur resize évite un frame artefact.

---

## ✅ Ce qui est bien (pas de note négative)

- Architecture globale saine : readers async tokio → channel → drain unique côté UI, pas de
  lock, pas de `unsafe` hors les `kill(2)` nécessaires.
- `VecDeque` + troncature à `MAX_OUTPUT_LINES` (`src/app.rs:194-197`) : O(1) des deux côtés,
  bonne idée.
- `process_group(0)` + `kill(-pgid, …)` (`src/process.rs:24`, `src/process.rs:74-80`) : le
  signalement de tout l'arbre de process est bien pensé, avec le fallback `stopping_pid`.
- Le diff interne de ratatui rend le coût du *render* lui-même négligeable — le vrai coût
  est en amont (points 1, 6), ce qui rend les quick wins d'autant plus rentables.
- `cargo build`, `cargo test`, `cargo clippy` passent après la mise à jour des dépendances
  (seuls 4 warnings clippy préexistants, sans lien).

---

## 🎯 Quick wins recommandés (ordre de ROI)

1. Cache du texte parsé (ou parse à l'ingestion) — point 1.
2. `select!` async + drain borné + redraw sur `dirty` — point 2.
3. `Arc<str>`/index à la place de `String` par ligne — point 3.
4. Snapshot frozen en `Arc` / parsé — point 4.
5. Poll `try_wait`/`is_group_alive` à 100 ms — point 5.
