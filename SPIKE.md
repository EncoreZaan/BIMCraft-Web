# Spike BIMCraft dans le navigateur — état au 30 décembre 2026

## Verdict, en une phrase

**Le code du spike est complet et compile pour `wasm32-unknown-unknown` (UI egui
entière incluse), mais le `.wasm` final n'a pas pu être produit sur cette VM :
la génération de code de `bimcraft-core` dépasse ses 6 Go de RAM, en wasm
comme en natif.** Il n'y a donc ni `dist/`, ni capture d'écran, ni preuve
d'exécution dans un navigateur à ce stade — ce serait malhonnête de prétendre
le contraire. Il manque une seule chose : lancer `apps/bimcraft-web/build.sh`
sur une machine avec ≥ 12 Go de RAM, puis servir `dist/` en HTTPS pour tester
sur l'iPad.

Base : commit `b367045d834c4c85ba3ed8597d57718ec85bfc04` (merge PR #1329,
30 déc. 2026), branche locale `web-spike`, aucun push, aucune publication.
Diff : 146 fichiers modifiés (+555/−257), plus `apps/bimcraft-web/`,
`crates/cowork/src/rand.rs` et ce fichier. Le clone propre du test de
compilation (`~/workspace/bimcraft-wasm-test/`) est intact.

## Ce qui est prouvé

| Vérification | Commande | Résultat |
|---|---|---|
| Compilation wasm complète (core + UI egui + satellites + point d'entrée web) | `cargo check -p bimcraft-web --target wasm32-unknown-unknown -j 2` | ✅ exit 0 |
| Compilation native après gating (syntaxe/cfg desktop préservés) | `cargo check -p bimcraft-ui-egui -j 1` | ✅ exit 0 (9 min 53) |
| Build `.wasm` final | voir « Le mur » ci-dessous | ❌ OOM sur cette VM |
| Exécution navigateur, capture, interaction | — | ⏳ pas encore, faute de build |

`cargo check` prouve la compilation, pas l'exécution : les stubs
`std::fs`/`std::thread` de la cible wasm peuvent encore échouer à l'appel
(voir « Limites connues »).

## Le mur : mémoire de compilation, pas le code

Tailles : `crates/core/src` = 577 760 lignes de Rust (`commands.rs` 45 514,
`model.rs` 22 276, `render.rs` 17 403, `view3d.rs` 13 530),
`crates/ui-egui/src` = 342 360 lignes. VM : ~8 Go de RAM, limite de cellule
6 442 450 944 octets, 1,5 CPU, swap 1 Go (`swapon` d'un fichier plus grand :
`Operation not permitted`).

`rustc --crate-name bimcraft_core` monte à **5,7–5,9 Go de RSS** puis est tué
(signal 9, OOM) ou thrash-e dans le swap. Configurations essayées, toutes en
échec sur `bimcraft-core`, wasm et natif confondus :

- release défaut `-j 2`, puis `-j 1` opt-level 2, 1, 0 ; codegen-units 1, 2, 4
- dev opt-level 0, debug=0, codegen-units 16, 32, 256
- `RUSTC_BOOTSTRAP=1 RUSTFLAGS="-C panic=abort -Z mir-opt-level=0 -C debuginfo=0"`
  (meilleure progression CPU, OOM à ~5 min quand même, y compris en relance
  pour réutiliser l'incrémental)
- `MALLOC_ARENA_MAX=1`, jemalloc en `LD_PRELOAD`, toolchain nightly
  1.103.0 (29 déc. 2026) : même mur
- build natif de `bimcraft-core` seul, mêmes réglages : OOM aussi — le crate
  demande simplement plus de 6 Go pour son codegen, quelle que soit la cible

Ce n'est donc ni un échec de BIMCraft, ni un échec de l'iPad : c'est un
problème de machine de build. Routes pour passer, par ordre de simplicité :

1. **Machine plus grosse** (PC de Téo 32 Go, ou un VPS 12 Go avec son accord
   explicite) : `apps/bimcraft-web/build.sh`, quelques minutes, puis servir
   `dist/`. C'est la route recommandée.
2. Découper `bimcraft-core` en plusieurs crates (gros chantier, décision
   upstream IPedrax).
3. Compiler en deux temps (bitcode LLVM par codegen-unit puis `llc`
   séquentiel) : faisable en théorie, fragile, non tenté.

## Modifications faites

### Micro-correctifs du test de compilation, réappliqués

- `crates/core/Cargo.toml` : dépendances cible wasm `getrandom` feature
  `wasm_js`, et `getrandom` 0.2 feature `js` (active le backend JS du
  getrandom de `ring` par unification de features).
- `crates/core/src/cloud/copc.rs`, `crates/core/src/cloud/index.rs` :
  fallback nuages de points, import `Seek` + `try_clone()` avant `seek`
  (`&File` n'implémente pas `Seek` en wasm).

### Gating wasm des modules desktop (stubs propres, code desktop intact)

Principe : `cfg(target_arch = "wasm32")` dans les crates satellites plutôt
que réécrire l'UI ; en wasm, chaque module renvoie une erreur propre ou ne
fait rien, jamais un panic.

- **Updater** (`crates/update/`) et **assistant réseau** (`crates/assistant/`) :
  `ureq` déplacé en dépendance `cfg(not(target_arch = "wasm32"))` (c'est
  `rustls`/`ring` via `ureq` qui bloquait) ; petit parser d'URL maison
  remplaçant `ureq::http::Uri` sur toutes les plateformes, pour garder les
  règles d'hôtes autorisés testables en wasm ; en wasm, `get`/`send`
  retournent une erreur propre (« not fetched / does not reach the network
  from a browser »).
- **Assistant, scellement** (`crates/assistant/src/seal.rs`) : natif
  `ring::rand::SystemRandom`, wasm `getrandom::fill` (Web Crypto).
- **Co-Work** (`crates/cowork/`) : `SecureRandom` de ring est scellé,
  impossible à implémenter pour un wrapper ; nouveau
  `crates/cowork/src/rand.rs` (`SysRand::fill` : ring en natif, getrandom en
  wasm), signatures `noise.rs` adaptées ; en wasm, `ephemeral()` retourne
  `Err("Co-Work does not run in a browser")` — pas de socket navigateur de
  toute façon.
- **PyAddins** (`crates/pyaddins/`) : `trash` en dépendance non-wasm ; en
  wasm, `Trash::Os` retourne une erreur propre au lieu de supprimer.
  (L'exécution Python elle-même n'est pas branchée par l'entrée web.)
- **Geofetch, plugin downloads** : non branchés par l'entrée web (pas de
  dossier, pas de thread plugins, pas de settings, pas de bridge, pas de
  check de mise à jour au démarrage).
- **Presse-papiers** (`crates/ui-egui/`) : `arboard` en dépendance non-wasm ;
  en wasm, `system_clipboard`/`on_clipboard` retournent `None`.
- **Dialogues fichiers** (`crates/ui-egui/src/dialog.rs`) : rfd est déjà
  async dans l'UI, mais en web un fichier choisi est des octets, pas un
  chemin, et tout l'aval ouvre des chemins. En wasm, `wait()` annule
  proprement (log + `None`) ; pas d'import fichier dans ce spike.
- **Divers UI** : `open_path` erreur propre en wasm, bouton dossier scripts
  PyAddins sans effet, `refresh_millihertz` retourne `None` (pas de fenêtre
  winit ; `requestAnimationFrame` pace les frames).
- **egui-winit vendored** (`vendor/egui-winit/`) : `arboard` exclu aussi en
  wasm32 (feature clipboard d'eframe) — correctif upstream-able.

### `web-time` : le piège runtime principal

`std::time::Instant::now()` et `SystemTime::now()` **paniquent** sur
`wasm32-unknown-unknown`. Il y en a ~140 usages non-test dans core+UI
(orbit, gpu, pacing, autosave…) : l'interface aurait paniqué à la première
interaction. Solution : crate `web-time` 1.1 (déjà dans `Cargo.lock` en
transitif), drop-in `Instant`/`SystemTime` — std en natif,
`performance.now`/`Date.now` en wasm. Ajouté au workspace et à 10 crates,
remplacement mécanique dans ~150 fichiers. C'est l'essentiel du diff en
nombre de fichiers, et c'est un changement propre à proposer upstream.

### Point d'entrée web (`apps/bimcraft-web/`, nouveau)

- `src/lib.rs` (entièrement `#[cfg(target_arch = "wasm32")]`) :
  `eframe::WebRunner` + canvas `#bimcraft-canvas`, logger console, panic
  hook vers `console.error` avec préfixe « BIMCraft panicked: ».
- Démarrage sans disque : session sur la maison d'exemple embarquée du core
  (`session.script(SAMPLE)`, `start_here()`), ou projet vide.
- Paramètres d'URL : `?model=empty` (projet vide), `?model=start` (page
  d'accueil sur l'exemple), défaut maison d'exemple ; `?lang=fr` (sinon
  langue du navigateur, sinon anglais) ; `?backend=gl` force WebGL2,
  `?backend=webgpu` force WebGPU, sinon wgpu choisit.
- `app.own_title_bar = false`, limites/features wgpu via
  `bimcraft_ui_egui::limits_for`/`features_for` comme le desktop.
- `index.html` : plein écran, `touch-action: none`, meta viewport iPad,
  `apple-mobile-web-app-capable`, overlay de chargement en français.
- `build.sh` : cargo release wasm + `wasm-bindgen --target web` + copie de
  `index.html` dans `dist/`, affiche les tailles (brut et gzip). Outils :
  `wasm-bindgen-cli` 0.2.129 (aligné sur le `Cargo.lock`), installé en espace
  utilisateur sur cette VM.

### Threads

Aucun thread WASM au premier passage : pas d'exigence COOP/COEP, pas de
`SharedArrayBuffer`. La plupart des `std::thread::Builder::spawn` du code
vérifient `is_ok()`, donc échouent proprement en wasm. Restent quelques
`std::thread::spawn` directs potentiellement paniquants s'ils sont appelés
(ex. `crates/ui-egui/src/assistant.rs:353`, spacemouse) — à vérifier à
l'exécution, l'assistant n'étant pas branché dans l'entrée web.

## Limites connues / non prouvé

- **Exécution jamais observée** : pas de build, donc pas de console, pas de
  capture, pas d'interaction testée. Premier lancement = vraie inconnue
  (panics runtime possibles : threads directs, `std::fs`, autosave).
- **Fichiers** : ni import (sélecteur = octets, core = chemins, pas d'API
  bytes évidente), ni export, ni persistance. Le modèle vit dans l'onglet ;
  fermer l'onglet = tout perdre. Ne pas travailler sur l'unique copie de
  quoi que ce soit.
- **Desktop seulement, absent ici** : PyAddins, CLI/MCP stdio, updater,
  Co-Work, plugins, assistant réseau, presse-papiers image/texte riche,
  dialogues natifs.
- **Gros modèles / IFC** face aux limites mémoire de Safari : non testés,
  probablement le vrai plafond à terme.
- **Tactile / Pencil** : egui gère le tactile de base, mais rien n'a été
  testé sur un vrai iPad ; l'UX Pencil (pression, gestes) est un chantier
  séparé.
- **Tests du dépôt non relancés** (notamment les tests update qui scannent
  les manifests pour la règle réseau : le déplacement de `ureq` en section
  target-cfg est à vérifier par la suite de tests native).
- **Taille du `.wasm`** : inconnue tant que le build n'a pas eu lieu
  (attendre plusieurs dizaines de Mo brut vu la taille du code ; gzip
  aidera, mais le premier chargement iPad se comptera en secondes).

## Hébergement pour tester sur l'iPad Pro M5 — décision à Téo

Rien n'a été déployé. Une fois `dist/` produit sur une machine ≥ 12 Go :

- **HTTPS obligatoire** en pratique : WebGPU et Web Crypto exigent un
  contexte sécurisé ; en HTTP simple, repli WebGL2 au mieux.
- **Option A — sous-domaine privé de Téo** (ex. un `*.blackboxia.trade`
  derrière son reverse-proxy habituel, accès restreint) : recommandé.
  Build non officiel d'un projet tiers, mieux vaut ne pas l'exposer
  publiquement sans l'accord d'IPedrax.
- **Option B — hébergement statique public** (GitHub Pages, Netlify…) :
  simple, mais publie un build non officiel de BIMCraft ; à ne faire
  qu'avec l'accord de l'auteur, idéalement via l'issue/PR upstream.
- **Option C — local** : servir `dist/` depuis le PC de Téo sur le réseau
  domestique ; Safari iPad en HTTP local = pas de WebGPU, tester alors
  `?backend=gl`.
- **COOP/COEP** : inutiles pour ce spike (mono-thread). À prévoir seulement
  si des threads WASM arrivent plus tard (`Cross-Origin-Opener-Policy:
  same-origin` + `Cross-Origin-Embedder-Policy: require-corp`).

## Suite proposée

1. Téo choisit la machine de build (son PC 32 Go, ou un de ses VPS 12 Go
   avec accord explicite) et l'hébergement (A recommandé).
2. Build + capture headless Chromium (backend par défaut, puis `?backend=gl`
   pour prouver WebGL2) + console, avant tout test iPad.
3. Test réel Safari iPad Pro M5 : démarrage maison d'exemple, orbite
   tactile, Pencil, `?model=empty`.
4. Ensuite seulement : issue/PR à IPedrax avec le journal ci-dessus
   (micro-correctifs + `web-time` + gating), si Téo le souhaite.

## Mise à jour 30 décembre 2026 (soir) : build produit, app en ligne

Le `.wasm` final a été produit et **BIMCraft démarre réellement dans un
navigateur** : interface complète en français sur la maison d'exemple
(capture headless Chromium, backend WebGL2/SwiftShader, console sans panic).

- **Repo** : https://github.com/EncoreZaan/BIMCraft-Web (public, version
  propre d'EncoreZaan, pas un fork ; upstream IPedrax/BIMCraft documenté).
- **Lien d'accès** : https://encorezaan.github.io/BIMCraft-Web/
  (`?lang=fr`, `?backend=gl` si WebGPU pose problème sur Safari).
  GitHub Pages déployé par `.github/workflows/web.yml` à chaque push `main`.
- **Tailles** : `bimcraft_web_bg.wasm` 417 585 778 octets brut,
  ~55 Mo gzip. C'est énorme (core+UI en opt-level 0) : premier chargement
  iPad long, optimisation de taille = chantier suivant (opt-level, strip,
  wasm-opt, découpage).
- **Panic runtime trouvé et corrigé** : `std::process::id()` dans
  `bimcraft_core::model::fresh_uid` panique sur wasm32 (« no pids on this
  platform ») ; remplacé par un compteur en wasm.
- **Build VPS oracle-vps** : tenté le 30 déc. au soir avec l'accord de Téo.
  Toolchain installée en espace utilisateur, `ring` exige clang pour wasm
  (wasi-sdk). En `-j 2`, la compilation a saturé les 12 Go sans swap : le
  VPS est resté injoignable ~1 h puis a redémarré de lui-même (k3s et T3
  repartis, aucun service cassé). Le build n'y a pas abouti ; c'est GitHub
  Actions qui a produit le `dist/` final (runner OOM-killé à `JOBS=3`,
  succès à `JOBS=1`). Le VPS a ensuite été **nettoyé complètement** :
  sources, target, cargo/rustup, wasi-sdk et logs supprimés, disque revenu
  à 81 Go libres comme avant la mission.
- **Non prouvé encore** : Safari iPad réel (WebGPU, Pencil, tactile),
  interaction d'édition, gros modèles. Le test iPad de Téo est la suite.

## Mise à jour 30 décembre 2026 (nuit) : optimisation taille + PWA

Autorisée par Téo (« Lance l'optimisation taille », puis autorisation
explicite de traiter le dépôt après un contrôle de risque). Travail sur
branche `opt-size`, fusionnée dans `main` après preuve, redéploiement Pages
au même lien.

- **Recette** : `bimcraft-core` + `bimcraft-ui-egui` en opt-level `s`
  (au lieu de 0), `strip=true`, `debug=0`, passe `wasm-opt -Os
  --all-features` (binaryen installé dans le workflow), toujours `JOBS=1`
  sur GitHub Actions. `panic=abort` écarté : 32 usages de `catch_unwind`
  dans le dépôt. Profil desktop intact (réglages dans `build.sh` web
  uniquement, surcharge `BIMCRAFT_OPT`).
- **Tailles mesurées** : wasm 417 585 778 → **82 474 776 octets brut**,
  gzip -9 ~55 Mo → **29 399 128 octets**. Artefact dist ~29,7 Mo.
- **Durée de build Actions** : ~33 min (run 52828344906, branche
  `opt-size`), contre ~9 min pour le build non optimisé. Le workflow ne
  déploie plus Pages que depuis `main`/tags : les essais sur branche
  produisent l'artefact sans toucher le lien public.
- **Vérification** : dist de la branche servi localement, Chromium headless
  WebGL2/SwiftShader, interface française + maison d'exemple affichées,
  console sans panic (`capture-optimisee-gl.png`).
- **PWA / cache iPad** : service worker versionné par SHA de build
  (`sw.js` tamponné par `build.sh`), cache de l'app complète après premier
  chargement, navigation network-first avec repli cache, anciennes versions
  purgées à l'activation, rechargement unique sur `controllerchange`.
  Manifest + icônes 192/512 pour l'écran d'accueil. Scénario de mise à jour
  non testé en navigateur réel (pas d'outil CDP dispo) : logique standard,
  à confirmer sur l'iPad de Téo.
- **Reste** : test Safari iPad réel (chargement, tactile, Pencil),
  allègement embarqué (langues, modules lourds) si 29 Mo reste trop.


## Import / export / persistance (30 décembre 2026, nuit)

Branche `import-fichiers`, build GitHub Actions 52855284624 (le premier essai,
52851125506, a échoué sur deux erreurs : egui 0.38 `DroppedFile` est un trait,
les octets se lisent en async). Wasm 83 319 801 octets, gzip -9 29 772 932
(avant : 82 474 776 / ~29,4 Mo).

- Cœur : `Session::open_bytes(name, bytes)` et `Session::save_bytes(name,
  compress)` ; `open_file` / `save_through` délèguent aux mêmes chemins en
  octets, le desktop est inchangé. Projet `.bimc`/`.bimt`/`.bimb`/anciens,
  IFC, exports registre (PDF, SVG, PNG, IFC, glTF…), famille `.bimf`.
- UI wasm (`web_files.rs`) : sélecteur système via rfd (`pick_file` + `read`),
  octets gardés sous le nom du fichier, les callbacks existants reçoivent ce
  nom comme chemin ; sauvegarde/export = téléchargement Blob ; glisser-déposer
  lu en async puis ouvert ; erreurs et avertissement gros fichier (> 64 Mio)
  en français quand l'interface est française. `.rvt` : message honnête, pas
  de lecteur navigateur.
- Persistance : pont `window.bimcraftStore` (IndexedDB, un emplacement) dans
  `index.html` ; autosave du modèle après 3 s de stabilité, restauration au
  démarrage sans `?model`, `?model=empty|sample` oublie le projet gardé.
- Preuves (Chromium headless, WebGL2/SwiftShader, artefact de la branche servi
  en local, console sans panic, 0 pageerror) : export `.bimc` 654 538 octets ;
  import d'un `.bimc` renommé « Projet importé (test) » (capture
  `capture-import-bimc.png` côté workspace) ; réexport aller-retour nom
  conservé ; rechargement sans `?model` = projet restauré avec message
  (`capture-restaure.png`) ; export PDF 43 181 octets `%PDF-` ; export IFC4.3
  99 361 octets `IFC4X3_ADD2` ; réimport de cet IFC, compte rendu français
  (4 plafonds, 11 composants, 4 portes, 1 sol, 5 quadrillages, 2 niveaux,
  1 toit, 4 pièces, 7 murs, 5 fenêtres ; `capture-import-ifc.png`).
- Limites : aperçu du dialogue d'export absent dans le navigateur (« could not
  start the preview », l'export fonctionne) ; imports secondaires chemin-basés
  non branchés ; Safari iPad réel, Pencil et gros modèles toujours à tester
  sur l'appareil. Rollback : `main` d'avant fusion = `073c464`.

## Synchronisation upstream 1.0.0 (31 décembre 2026)

Base de départ `b367045d` (30 décembre), upstream synchronisé à
`a8fe4fe8faab19ce33f98b0002a38004ab3d821c` (« Version 1.0.0 » `ffd4173`
incluse) : 125 commits, 420 fichiers, fusion trois voies sur les arbres
(base / notre `7149591` / upstream) **sans aucun conflit textuel** ; les
renommages `.github/workflows/` → `.github/workflows-upstream/` sont
préservés, seul `web.yml` reste actif. Sauvegarde avant synchro : branche
`backup/pre-sync-1.0.0-7149591` et tag `backup-pre-sync-1.0.0-7149591`.
L'historique de `main` n'est pas réécrit : l'accès GitHub d'Ambroise est
API-only (pas de push git), la greffe du vrai historique upstream
(1,44 Go) n'est pas transférable par l'API ; la base upstream de chaque
synchro est notée ici et dans le message de commit pour la suivante.
Licences copiées dans `dist/` au build (MIT/Apache, `NOTICE`, OFL des
polices, `crates/rvt` LICENSE/NOTICE), liens depuis la page de chargement.


## Co-Work web via relais aveugle (31 décembre 2026, branche `cowork-web`)

Idée de Gabriel Sévigny (issue IPedrax/BIMCraft#1388), demandée par Téo le
31 décembre au soir. Vérifié sur `main` `cba486e` : le crate Co-Work
compilait déjà en wasm, mais `noise.rs` refusait l'éphémère X25519 en
wasm (ring n'y a pas de SecureRandom) et le transport était TCP + threads.
Changements, branche `cowork-web` uniquement, `main` et lien public
intacts :

- X25519 navigateur via x25519-dalek (dépendance wasm seulement, octets
  Web Crypto) : handshake Noise NNpsk0 inchangé sur le fil.
- Transport coopératif dans `crates/cowork` : hôte et invité en machines
  à états pompées par frame egui, réutilisant chiffrement, framing,
  deltas, présence, leases et logique de session ; edits invité
  optimistes non bloquants comme sur desktop. Desktop LAN inchangé.
- Relais WebSocket aveugle dans `relay/` (Rust, salles par identifiant
  imprévisible distinct du code, 1 hôte + 8 invités, limites taille/
  débit/durée/IP, aucun stockage, aucun log de contenu) et variante
  Cloudflare Workers/Durable Objects prête à déployer dans
  `relay/cloudflare/`. **Rien déployé** : hébergement à choisir
  (Cloudflare gratuit recommandé, Oracle isolé, VPS dédié).
- UI française : créer une session (lien + code, copier), rejoindre via
  `?session=<salle>.<code>` ou saisie du lien, état et erreurs en
  français, quitter proprement, présence des autres. Qui a le lien peut
  rejoindre et modifier : dit dans le dialogue et le README.
- Limites : pas de knock via relais, pas de reconnexion auto invité web,
  pas de handover, undo/redo/script invité navigateur refusés (attente
  de réponse impossible), kick sans ban d'IP, bureau pas encore client
  du relais (mode WebSocket sortant additif à faire côté desktop).

Preuves (31 décembre 2026, soir) : build Actions de la branche vert
(run 53040811339, commit `368ce7a`, artefact `bimcraft-web-dist`
31 395 006 octets) ; relais Rust local (`cargo test` : 4 unitaires +
12 intégration verts, variante Cloudflare `tsc --noEmit` OK, rien
déployé) ; deux instances Chromium headless (WebGL2/SwiftShader) sur
l'artefact servi en local + relais local : A héberge depuis le dialogue
français, lien copié, B rejoint par le lien seul (« Vous avez rejoint
la session de Hôte », présence de l'hôte visible, « Guest a rejoint la
session » et « 1 connecté(s) » côté hôte), modifications dessinées des
deux côtés, console sans erreur ni panic. Limites du test : rendu
logiciel très lent (silence porté à 2 minutes pour les onglets
throttlés), propagation de l'edit hôte non confirmée visuellement sur
la capture invité, import/export/persistance non retestés sur ce
build, test unitaire natif de session relais écrit mais non lancé
(OOM sur la VM 6 Go), Safari iPad réel et Pencil toujours à tester.
`main` et le lien public intacts ; hébergement du relais à choisir
avant fusion.

## Co-Work web — relais public déployé (1er janv. 2027)

Relais Cloudflare Workers/Durable Objects déployé sur le plan gratuit :
`wss://bimcraft-cowork-relay.encorezaan.workers.dev` (worker
`bimcraft-cowork-relay`, classe `RelayRoom` en SQLite, sous-domaine
workers.dev du compte, observabilité désactivée, aucun secret, aucun DNS
touché). C'est le relais par défaut du dialogue Co-Work ; le code, l'app,
le lien et les versions restent sur GitHub. Le relais ne voit que des
octets chiffrés et peut refuser des sessions quand les limites du gratuit
sont atteintes. Fusionné dans `main` et redéployé sur le lien public le
1er janvier 2027 (sauvegarde `backup/pre-cowork-cba486e`).
