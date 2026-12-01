# jsonviewer — architektúra (1. fázis, jóváhagyásra)

Cél: több tíz GB-os JSON / NDJSON megnyitása <100 ms alatt az első sorokig, 60+ FPS görgetés,
rezidens memória a fájlméret ~0,1–1 %-a.

## 0. A legfontosabb döntés: NINCS teljes, csomópontonkénti index

Mért adat (serde_json 1.0.154, release, számláló allokátor):

| Reprezentáció | 1 000 000 csomópont (11,8 MB fájl) | Arány a fájlhoz |
|---|---|---|
| `serde_json::Value` | **94,9 MB** heap (+ `size_of::<Value>() == 32`) | 8,1× |
| Sűrű tape, 12 B/csomópont (lásd 3.2) | **12,0 MB** | 1,02× |
| Globális skeleton + checkpointok (3.1) | **~4 KB** | 0,03 % |

Tanulság: tömör, kis értékekből álló JSON-ban egy csomópont ~12 bájt a fájlban. *Bármilyen* csomópontonkénti
index ~1:1 arányú lesz — a „messze 1:1 alatt” követelmény csak **kétszintű** indexszel teljesíthető:

1. **Skeleton (globális, háttérben épül):** csak a nagy (≥ `T` = 256 KiB) konténerek + gyerek-checkpointok
   minden ≥ `C` = 64 KiB-onként. Memória ≤ `fájlméret / C × 16 B` + `fájlméret / T × ~80 B`.
2. **Ablak-tape (lokális, lusta):** a ténylegesen látható tartomány (≤ 64 KiB + egy < 256 KiB-os gyerek) sűrű,
   12 B/csomópont tape-je. A tape **nincs cache-elve**: minden `Doc::children` hívás újraparsolja az
   ablakot (0,4–130 µs, lásd 9.); az app csak a legutóbb kirajzolt sorokat tartja meg (3.4).

> **1. fázis utáni pontosítások (beépítve a 2. fázisban):**
> 1. Pass A mind a 4 belépő állapotot (`in_string` × `escaped`) kezeli — a chunkhatáron kettévágott
>    páratlan backslash-futam is helyes (4.).
> 2. `T` 1 MiB → **256 KiB**: a 64 KiB–1 MiB közti sűrű konténerek sem okoznak nagy ablak-parse-t.
>    A `u32` ablak-offset túlcsordulása konstrukció szerint kizárt (3.2).
> 3. A keresési ugrás csak a kiválasztott találat őseit nyitja ki (`RowModel::reveal`, 3.3, 5.).

## 1. Crate-felosztás (workspace)

```
jsonviewer_rust/
├─ Cargo.toml                 # workspace, közös lintek
├─ crates/
│  ├─ jv-core/                # 0 GUI-függőség: scanner, indexer, ablak-parser, row-modell, kereső
│  │  ├─ src/scan/            # strukturális osztályozó: skalár referencia + SIMD (SSE2/AVX2/NEON)
│  │  ├─ src/index/           # skeleton, checkpoint, sorszám-tábla, párhuzamos chunk-összefűzés
│  │  ├─ src/window.rs        # ablak-parser → Tape (12 B/csomópont)
│  │  ├─ src/rows.rs          # virtualizált sor-modell (expand-fa), JSON Path
│  │  ├─ src/search.rs        # párhuzamos memmem / aho-corasick
│  │  ├─ src/source.rs        # Source: mmap (alap) + pread kis LRU lapcache-sel (12./13. F11)
│  │  └─ src/edit/            # szerkesztés (15–16.): darablista, folt, sidecar, zár, helyben írás
│  └─ jv-app/                 # eframe UI, bináris neve: jsonviewer
```

A `jv-core` UI nélkül tesztelhető és benchmarkolható; az egui fordítási ideje nem lassítja a TDD-ciklust.

## 2. Szálmodell és adatáramlás

```
           ┌──────────────┐  8 MiB blokkok (pool: threads+2)  ┌───────────────────┐
 Lemez ──▶ │ Reader szál  │ ───────── bounded channel ──────▶ │ rayon pool        │
           │ szekvenciális│                                   │ Pass A: paritás   │
           │ read()       │ ◀──────── üres bufferek ───────── │ Pass B: struktúra │
           └──────────────┘                                   └─────────┬─────────┘
                                                                        │ ChunkSummary (sorrendben)
                                                              ┌─────────▼─────────┐
                                                              │ Stitcher szál     │ globális konténer-stack,
                                                              │ (sorrendtartó)    │ skeleton-építés
                                                              └─────────┬─────────┘
                                                                        │ IndexDelta (crossbeam)
 ┌─────────────────────────────────────────────────────────────────────▼─────────┐
 │ UI szál (egui): deltákat alkalmaz a frame elején, csak látható sorokat olvas   │
 │ mmap-ből, ablak-parse igény szerint. Soha nem vár zárra, nem olvas sokat.     │
 └───────────────────────────────────────────────────────────────────────────────┘
```

- **Indexelés `read()`-del, nem mmap-pel.** Ok: a mmap-elt oldalak a folyamat working setjébe számítanak
  (Task Manager / Activity Monitor GB-okat mutatna), és laphibákon keresztül nem garantált a szekvenciális
  I/O. Explicit `read()` fix buffer-poollal: korlátos RAM (pl. 10 × 8 MiB = 80 MiB csúcs indexelés alatt),
  tisztán szekvenciális olvasás HDD-n is. Windowson `FILE_FLAG_SEQUENTIAL_SCAN`
  (`OpenOptionsExt::custom_flags`, plusz függőség nélkül).
- **Megjelenítés mmap-pel** (`memmap2`): véletlen elérés, zero-copy, csak a látható ablak lapjai.
- **Progresszív megnyitás:** az első blokk 4 MiB (nem 8), a stitcher az első `IndexDelta`-t ennek végén
  azonnal küldi. A root gyerekszáma növekszik, amíg az indexelés fut; a görgetősáv a már ismert részre
  vonatkozik + egy „indexelés… 37 %” sor.
- **Pánikizoláció:** minden worker `catch_unwind` alatt fut; a hiba `IndexEvent::Failed`-ként érkezik a UI-hoz.
- **Megszakítás:** `Arc<AtomicBool>` cancel flag; új fájl megnyitásakor az előző indexelő leáll.

## 3. Adatstruktúrák

### 3.1 Skeleton (globális)

```rust
/// Csak span ≥ T (256 KiB) konténerek, pre-order sorrendben (start szerint rendezve).
/// Számuk ≈ fájlméret / T (patologikus mély láncnál × mélység).
pub struct BigContainer {
    pub start: u64,          // '{' / '[' offset (a virtuális gyökér: 0)
    pub end: u64,            // záró zárójel offset + 1 (indexelés közben: OPEN_END = u64::MAX)
    pub child_count: u64,    // NDJSON-gyökér: sorok száma
    pub parent: u32,         // index a containers tömbben, gyökér: u32::MAX
    pub kind: ContainerKind, // Root | Object | Array (a Root virtuális, JSON-ban és NDJSON-ban is a 0. elem)
    pub depth: u32,
    pub truncated: bool,     // hiba miatt lett lezárva (csonka fájl, NDJSON-sorvég, nem egyező zárójel)
    pub checkpoints: Vec<Checkpoint>,
}

#[repr(C)]
pub struct Checkpoint { pub offset: u64, pub ordinal: u64 } // 16 B

pub struct Skeleton {
    pub format: Format,
    pub file_len: u64,
    pub containers: Vec<BigContainer>,
    pub line_table: Vec<LineMark>, // { offset, newlines_before }: explicit párok (15. fejezet)
    pub line_stride: u64,          // alapértelmezés: 1 MiB (IndexConfig::line_stride)
    pub errors: Vec<ParseError>,   // offset + ok; sor/oszlop lustán a line_table-ből
    pub error_count: u64,
    pub indexed_until: u64,
    pub complete: bool,
}
```

A `line_table` indexeléskor `line_stride`-onként egy `LineMark { offset, newlines_before }` párt kap
(E1 óta explicit offsettel: a stride-kulcs egy hosszváltoztató mentés utáni átbázisolást nem élne túl).
`line_of(offset)` = bináris keresés a jelölőkön + újsorok megszámolása legfeljebb `line_stride` bájton.
Memória: 16 B / MiB (50 GB-nál ≈ 0,8 MB).

**Checkpoint-szabály:** az első gyerek mindig checkpoint; utána a `k`-adik gyerek kap checkpointot, ha
`child_start − utolsó_checkpoint ≥ C`. A checkpoint csak `(offset, ordinal)` párt tárol, parser-állapotot
nem: a kontextus implicit („a konténer `ordinal`-adik gyereke itt kezdődik”), és a checkpointok
konténerenként külön vektorban állnak.
Következmény: `k`-adik gyerek megkeresése = bináris keresés ordinalra + előrescannelés < `C` bájton.
Egy óriási gyerek átugrásához sem kell scannelni, mert az utána következő gyerek garantáltan checkpoint.

NDJSON ugyanez: a root egy virtuális tömb, a gyerek-elválasztó a `\n` (nyers újsor JSON stringben
érvénytelen, ezért a `\n` mindig rekordhatár) → a chunkolás triviálisan párhuzamos, paritásfázis nélkül.

### 3.2 Ablak-tape (lokális, lusta)

```rust
/// Egy korlátos bájttartomány teljes tape-je. Pre-order sorrend → minden részfa összefüggő tartomány.
#[repr(C)]
pub struct Node {
    pub off: u32,  // ablak-relatív offset; objektumtagnál a KULCS nyitó idézőjele
    pub skip: u32, // részfa mérete csomópontban (skalár = 1) → következő testvér = i + skip
    pub info: u32, // kind:3 | key:1 | partial:1 | big:1 | n:26 — konténer: gyerekszám; skalár: bájthossz (szaturál)
}
const _: () = assert!(std::mem::size_of::<Node>() == 12);
```

**`u32`-túlcsordulás kizárása (2. pontosítás):** minden pozíció `usize`/`u64`; `off` csak a
`base..=base + budget` tartományban képződik (`u32::try_from`, nem `as`), és `budget: u32`
(alapból `2 × (T + C)` = 640 KiB). Két korlát van:
- *puha* (`budget / 2`): új testvért csak ezen belül kezdünk → egy ott induló kicsi (< T) testvér
  biztosan befér a kemény korlátba;
- *kemény* (`budget`): ami ezen túllóg — csak egy T-nél nagyobb skalár lehet, pl. egy 5 GiB-os
  string —, az `partial` jelzést kap, és a parse megáll. A következő testvér a checkpoint-szabály miatt
  garantáltan checkpoint, így sosem scannelünk át rajta. Teszt: `huge_scalar_does_not_overflow_window`.

Nincs benne: szöveg, kulcs-másolat, szülő-pointer, nyitott/csukott állapot.
- **Szülő:** a sor-feloldás gyökértől lefelé halad, így a szülőlánc ingyen adódik (JSON Path-hoz is).
- **Kulcs/érték szöveg:** csak látható sorokhoz, mmap-ből, max. 4 KiB prefix dekódolva
  (escape-feloldás + `from_utf8_lossy` karakterhatáron vágva). Egy 500 MB-os base64 string sem lassít.
- **Nyitott/csukott:** külön struktúrában (3.3), ordinal-útvonallal — nem kell globális csomópont-sorszám.

### 3.3 Virtualizált sor-modell (expand-fa)

Csomópont-azonosító = a virtuális gyökértől vezető **ordinal-útvonal** (`Vec<u64>`). A sor-modell
offsetet nem tárol; a gyerekek eléréséhez az útvonalat a navigáció oldja fel `NodeRef`-re:

```rust
pub enum NodeRef {
    Big(u32),   // skeleton-beli nagy konténer indexe (a 0. a virtuális gyökér)
    Small(u64), // kicsi konténer: az érték kezdő bájt-offsetje ('{' / '[')
}

// rows.rs — privát, a RowModel belseje
struct Exp {
    child_count: u64,
    kids: Vec<(u64 /*ordinal*/, Exp)>, // kinyitott gyerekek, ordinal szerint rendezve
    prefix: Vec<u64>,                  // prefix[i] = a kids[..i] részfáinak látható sorai összesen
    rows: u64,                         // látható sorok e csomópont alatt (önmaga nélkül)
}
// rows(X) = X.child_count + Σ rows(kinyitott gyerek)
```

Fájl-offset tehát csak két helyen él a skeletonon kívül: a `NodeRef::Small`-ban és az app
útvonal → `NodeRef` cache-ében (`OpenDoc::refs`).

`row → ordinal-útvonal` (`RowModel::resolve`): szintenként bináris keresés a kinyitott gyerekek között
→ O(mélység × log E). A memória a *felhasználó által kinyitott* csomópontok számával arányos,
nem a fájllal. `ScrollArea::show_rows` csak a látható ~50 sort kéri; egymás utáni sorokhoz egyetlen
ablak-parse elég. Záró zárójel-sorok nincsenek (tree-view stílus: `▸ users  [ 1 204 331 ]`).

„Mindent kinyit”: csak az aktuális csomópont részfájában, plafon 10 000 újonnan kinyitott konténer
vagy 5 szint — ami előbb jön (`RowModel::expand_all`).

**Keresési ugrás (3. pontosítás):** `Doc::locate(offset)` csak *olvas* és útvonalat ad vissza;
a kinyitás a `RowModel::reveal(path)` dolga, amely kizárólag a cél őseit nyitja ki, a célt magát
és más ágakat nem. A 10 000 tárolt találat csak offset (80 KB) — kinyitás csak arra történik,
amelyikre a felhasználó ugrik. Teszt: `reveal_expands_only_the_target_ancestors`.
Minden mutáció iteratív (50 000 szint mély lánc tesztelve), a drop is.

### 3.4 Memória, 1 millió csomópontra (mért fájl: 11,8 MB, 1 000 000 csomópont)

| Tétel | Számítás | Bájt |
|---|---|---|
| Skeleton: nagy konténerek | 11,8 MB / 256 KiB ≈ 45 × ~80 B | ~3,6 KB |
| Checkpointok | 11,8 MB / 64 KiB ≈ 180 × 16 B | ~2,9 KB |
| Line table | 12 × 8 B | 96 B |
| **Rezidens index összesen** | | **~7 KB** |
| Ablak-tape, ha *minden* csomópont egyszerre tape-ben lenne | 1 000 000 × 12 B | 12 000 000 B (11,4 MiB) |
| Ablak-tape ténylegesen | nincs cache: hívásonként egy ablak (budget 640 KiB), a hívás végén eldobva | átmeneti |
| Látható sorok cache-e (`OpenDoc::cache`) | a legutóbbi `(top, n, version)` kérés sorai | ~50 sor |

50 GB-os fájlra (becslés ugyanezzel a képlettel): checkpointok ≤ 50 GB / 64 KiB × 16 B ≈ **12,2 MB**,
nagy konténerek ~200 000 × 80 B ≈ 16 MB (felső becslés, csak ha a fájl sok 256 KiB feletti konténerből áll),
line table 50 GB / 1 MiB × 8 B ≈ 0,4 MB → **~30 MB index**; tape-cache nincs. pread módban ehhez
jön a 4 MiB-os lapcache (64 × 64 KiB, 13. F11).
A folyamat teljes RSS-cél: < 150 MB (egui+renderer ~40–80 MB — becslés, a 3. fázisban mérjük).

## 4. Párhuzamos indexelés és chunk-határok

Chunkonként (4 MiB, az első 1 MiB) két menet, amíg a chunk forró a cache-ben
(lemezről egyszer olvasunk, RAM-ból kétszer):

**Pass A — idézőjel-paritás, 4 belépő állapotra (chunk-lokális, párhuzamos):**
64 bájtos blokkonként bitmaszkok (`"`, `\`), escape-elt idézőjelek kiszűrése a backslash-futamok
paritásával (simdjson-módszer). Az `in_string` hatása triviális (XOR a paritással), az `escaped`
hatása pedig csak a chunk eleji backslash-futamon múlik. Legyen `L` a futam hossza:
- `L < len`: belépő `escaped = true` esetén a `chunk[L]` bájt escape-státusza megfordul, minden más
  azonos → a paritás pontosan akkor fordul, ha `chunk[L] == '"'`;
- `L == len` (csupa backslash): idézőjel nincs, a kilépő escape-állapot fordul.

Így egyetlen menet után `quote_odd[2]` és `exit_escaped[2]` írja le mind a 4 állapot átmenetét
(`ChunkParity::apply`). NDJSON-ban, ha a chunkban van `\n`, a kilépő állapot a belépőtől független
(az utolsó sorvég utáni szakaszból számolva). Teszt: minden vágási pont × 4 belépő állapot a
bájtonkénti referenciával összevetve (`all_four_entry_states_match_reference`, `pass_a_four_states`).

**Sorrendi prefix (szekvenciális, O(chunkok száma) ≈ 12 800 db 50 GB-nál):** chunkonként
`(in_string, escaped)` belépő állapot. Ez egyetlen bitpár chunkonként — nem szűk keresztmetszet.

**Pass B — strukturális scan (párhuzamos, ismert belépő állapottal):** `{ } [ ] , :` és (NDJSON) `\n`
a stringeken kívül, lokális konténer-stackkel. A chunkon belül nyíló és záruló **kicsi** konténereket
eldobja, a **nagyokat** teljes rekordként adja át; a chunk-határon átnyúló szinteket részleges
rekordként (`gyerekszám`, `checkpointok`, `min. relatív mélység`). Ezen felül olcsó nyelvtani
állapotgép a strukturális tokenekre (pl. `{,` vagy `[:` → hiba offsettel). Skalárok tartalmát a
lusta ablak-parser validálja.

**Stitcher:** chunk-sorrendben összefűzi a részleges rekordokat a globális stackkel, `IndexDelta`-t küld.

> **4. fázis:** a Stage 2 is párhuzamos lett, a szekvenciális rész csak a tokenek 2–4%-át játssza vissza — lásd 11.
>
> **Megvalósítva (2. fázis) — egyszerűbb, mint fent:** Pass B csak tokenpozíciókat ad (`u32`
> chunk-relatív; a fajtát a bájt maga adja), a skeletont egyetlen szekvenciális `Builder`
> (stage 2) építi a tokenekből — ez a simdjson stage1/stage2 felosztása. A builder token-
> és nem bájtsebességgel fut. Hogy szűk keresztmetszet-e, azt a benchmark mutatja (9.); a
> chunk-lokális részleges rekordokra épülő párhuzamos stage 2 (NDJSON-ban soronként) csak
> akkor kerül be, ha a mérés ezt indokolja. Pipeline-RAM: `in_flight × (chunk + 4 B × token)`;
> a buffer csak a builder után kerül vissza a poolba.

**Hibás / csonka fájl:** az első N (=1 000) hiba rögzítve offsettel; az indexelés ott újraszinkronizál
(NDJSON: következő `\n`; JSON: a hibát tartalmazó konténer hibásként jelölve). EOF-nál nyitott
konténerek: „csonka fájl, 3 lezáratlan konténer” — a fa a beolvasott részig használható.

**SIMD stratégia:** 1) skalár referencia-implementáció (egyben teszt-orákulum), 2) autovektorizálásra
írt 64 bájtos blokk-osztályozó, mérés, 3) explicit `std::arch` SSE2 (x86_64-en mindig elérhető) /
AVX2 (runtime detect) / NEON. Minden SIMD-útvonalat differenciális proptest vet össze a skalárral.
Saját scanner kell: a sonic-rs / simd-json értékfát ad, nem forrás-offseteket; technikákat
átveszünk, a crate-et nem.

## 5. Keresés

- Háttérszál, ugyanaz a reader + buffer-pool, chunkonként `memchr::memmem::Finder` (rayon),
  `needle.len() − 1` átfedéssel a határokon. Kis-nagybetű-érzéketlen: `aho-corasick` (ASCII case-fold).
- A tűt kétféleképpen is keressük, ha JSON-escape-t igényel (`"`, `\`, vezérlőkarakter, nem-ASCII
  → `\uXXXX` formában is), mert a fájlban bármelyik alakban lehet.
- Találat = offset → `locate(offset)`: skeletonon lefelé (bináris keresés checkpointokon) → ablak-parse
  → ordinal-lánc → szülők kinyitása → sorindex → `scroll_to_row`. Kulcs/érték/írásjel besorolás
  ugyanitt; írásjelbeli „találatot” kihagyjuk.
- Az első 10 000 találat offsetje tárolva (80 KB), a számláló tovább fut.

## 6. UX-elemek → megvalósítás

| Funkció | Megoldás |
|---|---|
| Fa-nézet, számozott tömbelemek | 3.3 sor-modell; ordinal a feloldásból jön |
| Szintaktikai színezés | `egui::text::LayoutJob`, téma-függő paletta |
| Kereső (`Ctrl/Cmd+F`) | `egui::Modifiers::COMMAND` (macOS-en Cmd) |
| JSON Path másolás | ordinal-lánc + kulcsok → `$.users[42].email` (nem-azonosító kulcs: `$['a b']`) |
| Érték / részfa másolás | `ctx.copy_text` (eframe `clipboard` feature); > 64 MiB → „Mentés fájlba…” |
| Drag & Drop | `ctx.input(|i| i.raw.dropped_files)` |
| Állapotsor | fájlméret, gyerekszám/elemszám, index-progress, hibák száma, sor:oszlop |
| Téma | egui dark/light + `persistence` (téma, ablakméret, legutóbbi fájlok) |

## 7. Cargo.toml (workspace)

Verziók: `cargo search` / `cargo info` a crates.io indexből, 2026-11-26. Toolchain: rustc 1.100.0;
az eframe 0.37.0 MSRV-je 1.95.

```toml
# Cargo.toml (workspace gyökér)
[workspace]
resolver = "3"
members = ["crates/jv-core", "crates/jv-app"]

[workspace.package]
edition = "2024"
rust-version = "1.95"
license = "MIT OR Apache-2.0"

[workspace.lints.clippy]
unwrap_used = "deny"      # a „soha unwrap/expect” szabály fordítóval kikényszerítve
expect_used = "deny"
panic = "warn"
indexing_slicing = "warn" # parser-útvonalon get() / ellenőrzött szeletelés

[profile.release]
lto = "fat"
codegen-units = 1
panic = "unwind"          # worker-pánik elkapható, a UI életben marad
strip = true

[profile.bench]
inherits = "release"
debug = true              # profilozáshoz
```

```toml
# crates/jv-core/Cargo.toml
[package]
name = "jv-core"
version = "0.1.0"
edition.workspace = true
rust-version.workspace = true

[lints]
workspace = true

[dependencies]
memmap2 = "0.9.12"
memchr = "2.8.3"
aho-corasick = "1.1.5"
rayon = "1.12.0"
crossbeam-channel = "0.5.17"
thiserror = "2.0.21"

[dev-dependencies]
proptest = "1.12.0"
criterion = "0.8.2"
serde_json = "1.0.154"    # CSAK teszt-orákulum: érvényesség és értékegyezés ellenőrzése

[[bench]]
name = "index"
harness = false
```

```toml
# crates/jv-app/Cargo.toml
[package]
name = "jv-app"
version = "0.1.0"
edition.workspace = true
rust-version.workspace = true

[[bin]]
name = "jsonviewer"
path = "src/main.rs"

[lints]
workspace = true

[features]
default = ["glow"]
glow = ["eframe/glow"]
wgpu = ["eframe/wgpu"]

[dependencies]
jv-core = { path = "../jv-core" }
eframe = { version = "0.37.0", default-features = false, features = [
    "accesskit", "clipboard", "default_fonts", "persistence", "wayland", "x11",
] }
rfd = "0.18.0"
crossbeam-channel = "0.5.17"
```

Szándékosan kimarad: `arboard` (az eframe `clipboard` feature-je már hozza), `parking_lot` (a UI szál
birtokolja az indexet, csatornán kap deltát — nincs megosztott zár), `serde_json` a release binárisból,
`simd-json` / `sonic-rs` (lásd 4.).

**Renderer:** `glow` (OpenGL) az alapértelmezett a `wgpu` (eframe 0.37 default) helyett: kisebb bináris,
gyorsabb indulás, kevesebb RAM — következtetés, a 3. fázisban mérjük. macOS-en az OpenGL deprecated,
de működik; ha gond lesz, `--no-default-features --features wgpu`.

## 8. Ismert csapdák

- **mmap + külső csonkítás Unixon = SIGBUS.** Ha egy másik folyamat lerövidíti a megnyitott fájlt
  (logrotate), az olvasás a folyamatot öli meg, nem `Err`-t ad. A `Mmap::map` ezért `unsafe`; a
  pread mód: `Source::Pread` (13. fejezet, F11) — automatikus fallback, `--no-mmap`, UI-opció. Windows a mappelt fájl
  csonkítását eleve tiltja.
- **u32 csomópontszám nem elég globálisan** (50 GB ≫ 4,29 milliárd csomópont lehet) — ezért a globális
  azonosító az ordinal-útvonal (`u64` elemekkel), a kis konténer hivatkozása `u64` offset; `u32` csak
  ablakon belül és a nagy konténerek indexeként van.
- **Nagyon mély beágyazás** (pl. 10⁶ szint `[[[[…`): minden bejárás iteratív, explicit stackkel; nincs rekurzió.

## 9. Teszt- és benchmark-terv (2. fázis)

- Unit: escape-elt idézőjelek (`"a\\\"b"`, `\\\\"` paritás), páratlan/páros backslash-futam
  pontosan chunkhatáron, mély beágyazás (10⁵ szint), UTF-8 (több bájtos karakter chunkhatáron
  kettévágva, BOM), hibás JSON (hiányzó vessző, `]` vs `}` keveredés, csonka EOF), NDJSON (üres sorok,
  `\r\n`, hibás sor középen).
- Differenciális proptest: véletlen JSON × véletlen chunkméret (1 B … 64 KiB) → a párhuzamos
  skeleton ≡ az egyszálú referencia; az ablak-tape értékei ≡ `serde_json` dekódolás.
- Criterion: Pass A, Pass B GB/s egy magon; teljes index 1 GB szintetikus JSON-on és NDJSON-on;
  `locate(offset)` és `row → node` késleltetés.
- Célok (nem mért, terv): Pass A+B ≥ 1,5 GB/s/mag; első sorok < 100 ms; `row → node` < 50 µs.

### Mért eredmények (2. fázis, `cargo bench -p jv-core`, 64 MiB szintetikus adat, fejlesztői gép, Windows)

| Lépés | JSON | NDJSON |
|---|---|---|
| Pass A (paritás), 1 szál | 9,9 GiB/s | ~0 (csak az utolsó sorvég utáni szakasz) |
| Pass B (tokenizálás), 1 szál | 1,98 GiB/s | 2,03 GiB/s |
| **Stage 2 builder, 1 szál** | **583 MiB/s** | **637 MiB/s** |
| Teljes index, szekvenciális | 439 MiB/s | 481 MiB/s |
| Teljes index, párhuzamos pipeline | 496 MiB/s | 546 MiB/s |
| Skeleton mérete | 16,7 KiB (0,026 %) | 16,6 KiB (0,025 %) |

| Navigáció (64 MiB, 412 000 elemű tömb) | Idő |
|---|---|
| 50 gyerek a tömb elejéről | 14,7 µs |
| 50 gyerek a tömb közepéről (checkpoint + < 64 KiB scan) | 105 µs |
| `locate` egy fájlközépi találatra | 551 µs |
| Kis objektum ablak-parse | 0,42 µs |

**Következtetés (2. fázis; a 4. fázisban megoldva, lásd 11.):** a párhuzamos pipeline **builder-korlátos** (~0,5 GB/s): a stage 1 bőven gyorsabb,
de a szekvenciális stage 2 nem. NVMe-n (3+ GB/s) ez 50 GB-ra ~100 s indexelést jelent. A következő
lépés a párhuzamos stage 2: NDJSON-ban soronkénti (chunk-lokális builder + sorrendi összefűzés),
JSON-ban chunk-lokális részleges konténer-rekordokkal (4. eredeti terve). A UI-t ez nem blokkolja,
a görgetés az indexelés alatt is működik.

## 10. 3. fázis: egui UI — megvalósítás és mért eredmények

**Felépítés (`crates/jv-app`):**
- `doc.rs` — `OpenDoc`: mmap + delta-alapú skeleton + `RowModel` + útvonal→`NodeRef` cache. A látható
  sorokat szülőnként egyetlen `children()` hívással kéri le, és csak akkor számolja újra, ha a
  pozíció vagy a modell verziója változott.
- `tree.rs` — **saját virtualizált lista** `u64` sorindexszel. Szándékosan nem `ScrollArea::show_rows`:
  f32 tartalommagassággal 100 M sor × 20 px ≈ 2·10⁹ px, ahol az f32 felbontása ~128 px. Saját görgetősáv,
  egérgörgő, billentyűk (↑↓, PgUp/PgDn, Home/End, ←→ nyit/zár/szülő, Enter, Ctrl+C), helyi menü.
- `app.rs` — eszköztár, `Ctrl/Cmd+F` keresősáv (Enter/F3: következő, Shift+Enter: előző), állapotsor
  (fájl, méret, formátum, elemszám, index-progress, hibák + ugrás az elsőre, indulási idő, képkocka-CPU,
  RAM: working set/RSS + csúcs + privát), drag & drop, sötét/világos téma (perzisztálva).
- **Háttérkeresés** (`jv_core::search`): saját szál, szekvenciális `read` 16 MiB-os blokkokban,
  blokkon belül rayon-párhuzamos aho-corasick, átfedéssel a határokon. Az UI szál csak `try_recv`-vel
  veszi át a találatokat (nem blokkol); az első találatra automatikusan ráugrik. 10 000 offset tárolva,
  a darabszám tovább fut. Tétlenül 0 % CPU (repaint csak háttérmunka alatt, 20 Hz).
- `measure.rs` — `--measure out.json [--search X] [--screenshot kép.png]`: valódi ablakban végigjátszik
  egy forgatókönyvet és JSON-ba írja a mért értékeket. Futtatás: `testdata/measure.ps1`.

**Mért eredmények** (release, Windows 11, glow; a fájlokat a generálás után közvetlenül mértük, tehát
az OS page cache-ében voltak — hideg lemezről az indexelés és a keresés I/O-korlátos lesz):

| | tiny (31 B) | JSON 1 GiB | NDJSON 1 GiB | JSON 5 GiB |
|---|---|---|---|---|
| Folyamatindítás → első képkocka | 110 ms | 111 ms | 108 ms | 110 ms |
| Megnyitás → első sorok | 47 ms | 48 ms | 50 ms | 50 ms |
| Teljes index | — | 1,67 s (613 MiB/s) | 1,33 s (773 MiB/s) | 8,05 s (636 MiB/s) |
| Görgetés (képkocka-CPU, átl. / p95) | 0,10 / 0,19 ms | 0,47 / 0,56 ms | 0,46 / 0,54 ms | 0,48 / 0,59 ms |
| Keresés: első találat / teljes | 16 ms / 1 ms | 133 / 254 ms | 133 / 242 ms | 16 / 1162 ms (3,58 M találat) |
| Ugrás találatra (locate + reveal) | <0,01 ms | 0,62 ms | 0,57 ms | 0,87 ms |
| Working set index után | 83 MiB | 90 MiB | 92 MiB | 92 MiB |
| Privát memória index után | 99 MiB | 102 MiB | 103 MiB | 108 MiB |
| Working set csúcs (indexelés alatt) | 92 MiB | 140 MiB | 137 MiB | 143 MiB |

Értelmezés:
- **Alapvonal ≈ 83 MiB working set / 99 MiB privát** — ennyi egy üres egui + glow + GPU-driver
  folyamat ezen a gépen. Az 5 GiB-os fájl ehhez index után **+9 MiB**-ot ad (0,17 %).
- Az indexelés alatti +50 MiB a pipeline buffer-poolja (`in_flight` = min(szál, 4) + 2 chunk + tokenek);
  a vége után felszabadul.
- A görgetés legrosszabb esete (minden képkockán ~1000 sor ugrás, cache-találat nélkül) 0,6 ms CPU —
  a 16,7 ms-os 60 FPS-keretnek ~4 %-a.
- A working set a mmap-elt fájl éppen érintett lapjait is tartalmazza (megosztott, az OS visszaveheti);
  az állapotsor ezért a privát memóriát is mutatja.

**Ismert korlátok:** a kis/nagybetű-érzéketlen keresés csak ASCII-re érvényes; a még nem indexelt
részre eső találatra ugrás „még nem indexelt” üzenetet ad (az indexelés végén működik); az egui
alapfontjaiban nincsenek emoji-ikonok, ezért a gombok szövegesek. A Stage 2 párhuzamosítása a
4. fázis (opcionális gyorsítás).

## 11. 4. fázis: párhuzamos Stage 2

**Ötlet (`jv_core::index::parallel`):** egy chunkon belül megnyitott konténer állapota a nyitásától
kezdve lokálisan ismert, így a teljes belseje (gyerekszám, checkpointok, `T`-előléptetés, hibák és
helyreállítás) a workeren, a szekvenciálissal azonos kóddal számolható — ez a **szegmens**. A stitcher
csak azt játssza vissza a valódi builderen, ami a chunk elején nyitott, ismeretlen külső keretre hat
(0. relatív mélységű tokenek), és befűzi a szegmensek eredményét:
1. a külső keretek előléptetése a szegmens utolsó tokenjéig,
2. a nyitó token `value_start`-ja a külső kereten,
3. a szegmens konténerei index-, szülő- és mélységeltolással (a pre-order sorrend miatt bitre azonos),
4. hibák sorrendben a globális korláttal (`error_floor`: szegmensenként legfeljebb `max_errors` tárolva),
5. farok-szegmensnél a nyitva maradt keretek a globális stackre.

Ahol a lokális döntéshez külső tudás kellene — lokális pár nélküli, nem egyező záró zárójel, illetve
NDJSON-sorvég nyitott lokális keretben —, ott a szegmens elejétől a chunk végéig **nyers visszajátszás**
jön: helyes, csak lassabb, és csak hibás bemenetnél fordul elő. NDJSON-ra ugyanez a mechanizmus a
„chunk-lokális építés + sorrendi összefűzés”: soronként egy szegmens és egy visszajátszott sorvég.

**Ekvivalencia-bizonyíték (tesztek):** `index_slice_staged` (determinisztikus, egyszálú) és
`index_stream` (valódi párhuzamos) ≡ `index_reference`, a deltákból felépített skeleton is.
Proptestek: véletlen JSON 1 B–64 KiB chunkokkal, NDJSON, szemét-bemenet 0–5 `max_errors`-szal, elrontott
és csonkolt valid JSON; célzott tesztek: chunkhatáron átnyúló nem egyező zárójelek (minden vágási pont),
NDJSON lezáratlan sorok, 3000 szint mély beágyazás 1–7 bájtos chunkokkal, alapértelmezett `T`/`C`
többmegabájtos dokumentumon, ahol 256 KiB feletti konténerek nyúlnak át chunkhatárokon. Mélyebb futtatás:
`PROPTEST_CASES=5000 cargo test --release stage2` → 20 000 véletlen eset, 0 eltérés.

**Hangolás (mérve, `examples/index_file.rs`, 1 GiB JSON, meleg cache, 16 szál):**

| Chunk × in_flight | Sebesség | Csúcs RSS (folyamat) |
|---|---|---|
| 4 MiB × 6 (3. fázis beállítása) | 1202 MiB/s | 80 MiB |
| 1 MiB × 18 (globális rayon-pool) | 1673 MiB/s | 67 MiB |
| **512 KiB × 17 (saját pool, n − 1 szál)** | **1904 MiB/s** | **36 MiB** |

Új alapértékek: `chunk_size` = 512 KiB (az első blokk marad 1 MiB), `in_flight` = worker + 2,
saját worker-pool `n − 1` szállal (egy mag mindig a UI-é), a token-vektor előre méretezve, tömör
(36 B-os) szegmensrekord. Az indexelő és a kereső `notify` callbackkel ébreszti a UI-t (nincs polling),
és a megnyitás legfeljebb 25 ms-ot vár az első deltára, hogy már az első képkocka tartalmat mutasson.

**Benchmark (`cargo bench`, 64 MiB, ugyanazon a gépen):**

| | 3. fázis | 4. fázis |
|---|---|---|
| Stage 2, szekvenciális rész (JSON / NDJSON) | 583 / 637 MiB/s (teljes builder) | **6,9 / 5,8 GiB/s** (csak stitch) |
| Visszajátszott tokenek aránya | 100% | 2,13% / 3,85% |
| Teljes párhuzamos index (JSON / NDJSON) | 496 / 546 MiB/s | **1,69 / 1,66 GiB/s** |

**Az app mérőmódjában (`testdata/measure.ps1`, meleg page cache, release, Windows 11):**

| | JSON 1 GiB (3. → 4.) | NDJSON 1 GiB (3. → 4.) | JSON 5 GiB (3. → 4.) |
|---|---|---|---|
| Megnyitás → első sorok | 48 → **11 ms** | 50 → **9 ms** | 50 → **10 ms** |
| Folyamatindítás → első sorok | 158 → **127 ms** | 159 → **124 ms** | 158 → **129 ms** |
| Teljes index | 1,67 → **0,59 s** | 1,33 → **0,48 s** | 8,05 → **2,56 s** |
| Index-sebesség | 613 → **1733 MiB/s** | 773 → **2156 MiB/s** | 636 → **1998 MiB/s** |
| Working set csúcs | 140 → **128 MiB** | 137 → **128 MiB** | 143 → **134 MiB** |
| Working set / privát index után | 90 / 102 → 93 / 108 MiB | 92 / 103 → 93 / 109 MiB | 92 / 108 → 97 / 118 MiB |
| Görgetés (CPU/képkocka, p95) | 0,56 → 0,76 ms | 0,54 → 0,90 ms | 0,59 → 0,62 ms |
| Keresés / ugrás | változatlan | változatlan | változatlan |

Megjegyzések:
- Az első képkocka 10–15 ms-mal később jön (a megnyitás megvárja az első deltát), de már tartalommal;
  a folyamatindítástól az első látható sorokig összességében ~30 ms-mal gyorsabb.
- A görgetés p95 enyhe emelkedése mérési zaj a 16 szálas gépen (0,6–0,9 ms a 16,7 ms-os keretből).
- **Hideg lemez:** a D: egy 7200 rpm-es SATA HDD (~200 MB/s). Cache nélkül az indexelés lemezkorlátos
  (szekvenciális olvasás, fejugrálás nélkül): az 1–5 GiB-os fájlok 183–187 MiB/s-mal mentek. **Mért, 50 GiB
  JSON (nagyobb a 32 GiB RAM-nál, tehát valódi hideg olvasás):** 360 s, 142 MiB/s, első delta 4,3 ms,
  0 hiba, csúcs RSS 73 MiB (`examples/index_file.rs`, még 1 MiB-os chunkokkal; a sebességet a lemez
  korlátozza, nem a chunk-méret).
### 11.1 Javítás: `FILE_FLAG_SEQUENTIAL_SCAN` eltávolítva

Tünet (felhasználói jelzés): a release exe-ben ugyanaz az 1 GiB-os fájl minden megnyitáskor ~5,5 s
alatt indexelődött — vagyis mindig a HDD-ről, sosem a gyorsítótárból. Mérve (`examples/diskread.rs`,
ugyanazon tartomány kétszeri olvasása): a flaggel a második olvasás is lemezről jött (199 MiB/s),
flag nélkül a gyorsítótárból (8012 MiB/s). A hideg olvasást a flag nem gyorsította (váltakozó,
érintetlen tartományokon 134–197 MiB/s mindkét esetben). A kérésméret (512 KiB–16 MiB) sem számít HDD-n.

A flag a 2. fázis óta benne volt; a korábbi gyors mérések azért voltak gyorsak, mert a fájlok a
generáláskor (írás) normál prioritással kerültek a gyorsítótárba. Javítás után, az appban, ugyanaz
az 1 GiB-os fájl háromszor egymás után: **5,93 s (hideg HDD) → 0,62 s → 0,65 s**.
## 12. Torture-tesztek (szerkezet- és tartalom-alapú szélsőségek)

Eszközök: `tests/common/torture.rs` (esetek), `tests/torture.rs` (automatikus; az ismert hibák
`#[ignore = "ismert hiba ..."]`-ral, futtatás: `--include-ignored`), `examples/gen_torture.rs`
(fájlok), `examples/torture_report.rs` (diagnosztika), `testdata/torture_ui.ps1` (valódi app,
mérőmód + képernyőkép).

**Ami átment:** egyik eset sem fagyott le (a folyamat minden esetben válaszolt, tétlen CPU-val), az
index minden bemeneten — a bináris fájlokon is — bitre egyezik a referenciával. A 500 szint mély
`locate` (0,18 ms, 501 elemű útvonal), az `é` → `é` keresés, a surrogate-párok és a magányos
surrogate (U+FFFD) dekódolása, a csonkolt fájl hibajelzése és az NDJSON üres sorok rendben vannak.
Futás közben: hozzáírás OK (a megnyitáskori hossz marad); csonkítást és törlést a Windows megtagadja,
amíg a fájl mappelve van.

**Talált hibák:**

| # | Eset | Tünet | Javaslat |
|---|---|---|---|
| F0 ✅ | ws_1_5mib | Ablakon túl kezdődő stringnél a hossz-kivonás alulcsordult: debugban **pánik**, release-ben hibás érték | javítva (telített kivonás) |
| F1 ✅ | UTF-8 BOM | Valid JSON **üres nézet**, 0 hiba | BOM átugrása (tokenizer, felismerés) |
| F2 ✅ | bináris / UTF-16 | Üres nézet, 200 000+ értelmetlen hiba | tartalom-szimat megnyitáskor, egyértelmű üzenet |
| F3 ✅ | hibás skalár / nyers vezérlőkarakter | A lokális parser megáll, a konténer további elemei **eltűnnek**, „csonka/hibás” jelzés, miközben az index 0 hibát mutat | toleráns ablak-parser: `Invalid` csomópont és továbblépés |
| F4 ✅ | 1 MiB kulcs, 50 MiB string, 1,5 MiB ws | Ablakon (640 KiB) túlnyúló kulcsnál a tag és az utána következők eltűnnek; valid érték „csonka/hibás” | string-szkennelés a string saját kezdetétől korlátozva; `children()` checkpointra ugrik, ha a tape nem folytatható |
| F5 ✅ | 64 MiB ws, 50 MiB string | Első sorok 477 ms, ugrás 236 ms; a `decode_string` minden képkockán végigkeresi a string hátralévő 25–50 MB-ját (3 ms/képkocka, +50 MiB WS) | SIMD whitespace-átugrás, korlátos `decode_string`, checkpoint-ugrás |
| F6 ✅ | 500 szint | 16 px/szint behúzás → ~60 szint felett a szöveg kilóg, a sorok üresnek látszanak | behúzás-plafon + mélységjelző |
| F7 ✅ | spec. kulcsok | JSON Path nem escape-eli a vezérlőkaraktereket; `$` kulcs → `$.$` | `key_segment` javítása |
| F8 ✅ | héber, arab, emoji, Zalgo | Tofu (□) — az alap egui-fontokban nincsenek ilyen glifek; Zalgo-jelek átfolynak a szomszéd sorokra; nincs bidi | eframe `system_fonts` feature (rendszerfontok fallbacknek), soronkénti clip; bidi: egui-korlát |
| F9 ✅ | 400 KiB kulcs | A kulcs kitölti a sort, az érték nem látszik | kulcs-megjelenítés rövidebb plafonnal |
| F10 ✅ | találat 25 MB-tal egy string belsejében | Az ugrás jó, de a sorban nem látszik, hol a találat | a találat környezete (±60 B) a keresősávban |
| F11 ✅ | pread-fallback | Nincs megvalósítva (a terv állította). Windowson a mmap blokkolja a fájl csonkítását/törlését más folyamatoknak; Unixon külső csonkítás = SIGBUS | `Source::Pread` (pozicionált olvasás + kis lapcache), hálózati meghajtókra / opcióként |
## 13. F1–F11 javítások és visszamérés

| # | Megoldás |
|---|---|
| F1 | A fájl eleji UTF-8 BOM-ot az indexelő **szóköznek** látja (a pozíciók nem tolódnak, az ekvivalencia chunkhatártól független — teszt 1–11 bájtos chunkokkal); `detect_format` átugorja. |
| F2 | `sniff_content`: csak az első 8 KiB (UTF-16 BOM, NUL-bájtok aránya / páros-páratlan eloszlása, vezérlőkarakterek). Nem szövegnél az indexelő nem indul el; tájékoztató sáv „Megnyitás mégis” gombbal. |
| F3 | Toleráns ablak-parser: hibás skalár → `Invalid` csomópont és továbblépés; vezérlőkarakter / ismeretlen escape stringben elfogadva; hiányzó vessző/kettőspont/kulcs/érték, felesleges vessző, nem egyező zárójel → a builderével azonos helyreállítás, a hiba rögzítve, a parse nem áll le. Végzetes csak a fájlvég és (NDJSON-ban) a sorvég maradt. |
| F4 | String- és kulcsszkennelés a string SAJÁT kezdetétől `STRING_SCAN_CAP` = 16 MiB-ig; egy 0. szintű érték saját budgetet kap. A `Doc` a következő ordinal checkpointjára ugrik, ha a szalag nem folytatható. A `u32` offset-biztonságot a `rel()` ellenőrzött konverziója adja. |
| F5 | SIMD whitespace-átugrás (`scan::skip_whitespace`, rövid futamnál bájtonként), 0. szinten a whitespace-futam hossza korlátos (→ checkpoint-ugrás); `decode_string` csak a szükséges hosszon keres. |
| F6 | Behúzás 24 szintnél megáll, felette `»mélység` jelző. |
| F7 | `key_segment`: vezérlőkarakterek escape-elve (`\n`, `\u0000`), `$` kulcs → `['$']`, csak ASCII-azonosító megy pont-jelöléssel. |
| F8 | eframe `system_fonts` (igény szerinti rendszerfont-fallback, csak hiányzó glifnél tölt), soronkénti clip. Héber és arab (összekötve), emoji és Zalgo helyesen. |
| F9 | Kulcs-megjelenítés 60 karakterig, az érték mindig látszik. |
| F10 | A találat környezete (±40 B, a találat kiemelve) a keresősáv alatti sorban; a mintahossz a ténylegesen illeszkedő (pl. `é`-s) változatból. |
| F11 | `Source` két móddal: **mmap** (alap, zero-copy) és **pread** (pozicionált olvasás, 64 × 64 KiB LRU). A navigáció egy `ByteSource` absztrakción fut (`Bytes`-nézet abszolút offsetekkel); pread-ben a `Doc` ablakot kér, és ha az a fájl vége előtt elfogy, négyszeres ablakkal újrapróbál (max. 64 MiB). Automatikus fallback, ha a map nem sikerül; `--no-mmap`; „mmap nélkül” UI-opció (perzisztálva); az állapotsor mutatja a módot. |

Tesztek: 81 (jv-core 61 unit + 2 integrációs + **12 torture, 0 `#[ignore]`**, jv-app 6). Új: pread ≡ mmap
navigáció minden torture-esetre és egy 40 000 elemű dokumentumon, BOM-ekvivalencia apró chunkokkal,
toleráns hibakezelés, tartalom-szimat, LRU-kilakoltatás. Stage 2 ekvivalencia: 5000 eset/proptest, 0 eltérés.

**Visszamérés (`testdata/measure.ps1`, meleg cache; 4. fázis → most, két futás tartománya):**

| | tiny | JSON 1 GiB | NDJSON 1 GiB | JSON 5 GiB |
|---|---|---|---|---|
| Folyamatindítás → első képkocka | 122 → 117–119 ms | 123 → 123 ms | 119 → 121–128 ms | 125 → 133–145 ms |
| Megnyitás → első sorok | 3 → 3 ms | 11 → 11–15 ms | 9 → 9–10 ms | 10 → 12–13 ms |
| Teljes index | — | 0,59 → 0,61–0,63 s | 0,48 → 0,51–0,52 s | 2,56 → 2,60–2,62 s |
| Görgetés p95 (CPU/képkocka) | 0,22 → 0,28 ms | 0,76 → 0,74 ms | 0,90 → 0,69 ms | 0,62 → 0,83 ms |
| WS index után | 82,9 → **84,2 MiB** | 93,0 → 93,0 MiB | 92,9 → 93,6 MiB | 96,8 → 97,7 MiB |
| WS csúcs | 92,4 → 93,4 MiB | 128,3 → **120,1 MiB** | 127,7 → **118,4 MiB** | 133,7 → **125,9 MiB** |

- **F8 (`system_fonts`):** az indulás és az alap-RAM érdemben nem változott (első képkocka ±10 ms, a
  szórás határán; alap WS +1,3 MiB). A fontok igény szerint töltődnek — csak ha egy karakterhez nincs
  glif (a speciális kulcsos fájlon: első sorok 3 ms, WS 96 MiB). A bináris 7,19 → 7,79 MiB.
- Az index ±5%-a mérési zaj: a `cargo bench` szerint a pipeline 1,66–1,67 GiB/s (4. fázis: 1,66–1,69).
- **Navigációs mikrobench:** 50 gyerek 110 → 126–130 µs, `locate` 0,58 → 0,70 ms, kis objektum
  0,44 → 0,50–0,65 µs (+15–45%) — a toleráns állapotgép és a nézet-absztrakció ára. A felületen nem
  látszik (görgetés p95 < 1 ms a 16,7 ms-os keretből).
- **pread mód** (`--no-mmap`): 1 GiB / 5 GiB — első sorok 13 / 15 ms, görgetés p95 1,21 / 1,09 ms,
  ugrás 0,9 / 1,2 ms, memória azonos az mmap-pel.
- **Torture a UI-ban:** ws_64mib első sorok 477 → **63 ms**, ugrás 236 → **7,3 ms**; longkey_bigstr görgetés
  p95 2,98 → **0,24 ms**, WS-csúcs 161 → **126 MiB**; BOM-os JSON megjelenik; bináris / UTF-16 / exe →
  tájékoztató sáv. Maradék: a ws_64mib WS-csúcsa 233 MiB — ezek a 64 MiB-os whitespace-futamok mmap-elt,
  megosztott (visszavehető) lapjai, amelyeket egy kulcs és értéke közti whitespace átugrása érint; a
  privát memória ~100 MiB marad.
## 14. F5: újratöltés és külső változásfigyelés

**Elv:** nincs automatikus újraindexelés (egy félig kiírt mentést nem olvasunk be magunktól, egy aktív
log nem pörgeti a CPU-t). Változáskor csak egy jelzés jelenik meg; az újraolvasás a felhasználó döntése
(F5, eszköztár „🔄 Újratöltés”, vagy a sáv gombja).

**Változásfigyelés (`jv-app/src/watch.rs`):**
- Ujjlenyomat: `metadata()` → méret + `modified()`. A megnyitás **előtt** vesszük, így egy közben
  történt írás legfeljebb fölösleges jelzést okoz, kimaradót nem. Ismert korlát: azonos méretű átírás
  az időbélyeg felbontásán belül (NTFS 100 ns, FAT 2 s) nem látszik.
- `FileWatch`: egy `jv-watch` nevű alvó szál. Fókuszban 1,5 s-onként egy `metadata()`, és **csak
  változáskor** ébreszti a UI-t (`request_repaint`). Fókusz nélkül a condvaron alszik. Fókusz
  megszerzésekor azonnal ellenőriz. A `metadata()` a zár nélkül fut (lassú hálózati meghajtó sem fogja meg a UI-t).
  Az első változatban a képkocka-ciklusból ellenőriztünk, és ehhez 1,5 s-onként újrarajzoltunk:
  ez fókuszban tétlenül ~140 ms CPU-t vitt el 20 s alatt. A szállal ez **0 ms**.
- Generáció-számláló: egy újranyitás után a régi fájlra vonatkozó eredmény nem szivárog át.
- Jelzések: *megváltozott* (+/− méretkülönbséggel), *törölték / átnevezték* (a nézet a megnyitáskori
  tartalmat mutatja — nyitott handle / mmap mellett az adatok olvashatók maradnak), *nem érhető el*.
  Az „Elrejtés” az adott fajtát a következő megnyitásig elnémítja (aktív lognál különben visszajönne).

**Életciklus (`App::open_with`):** keresés-handle eldobása (cancel) → `doc = None` (az `IndexHandle`
Drop-ja cancel; a `Source` Drop-ja unmap / handle-zárás) → **csak utána** az új `Source::open`. Az
mmap / pread a felhasználói beállításból jön (a `--no-mmap` és a „mmap nélkül” megmarad). Megnyitási
hiba (zárolás: Windows 32/33, `NotFound`, `PermissionDenied`) → érthető üzenet + „Újrapróbálás (F5)”;
a mentett nézet ilyenkor is megmarad, és a következő sikeres próbálkozás visszaállítja.

> **Windows-csapda (mmap mód):** amíg a fájl mappelve van, más program nem tudja **csonkítani**
> (`ERROR_USER_MAPPED_FILE`, os error 1224): az átírva mentő szerkesztők hibát kapnak, a hozzáfűzés
> működik. Teszt: `dropping_the_doc_releases_the_mapping`. Élő, átírt fájlhoz a pread mód való.

**Nézet-visszaállítás (`jv-app/src/restore.rs`):**
- **Szemantikus útvonal**: objektumtagnál kulcs + a régi ordinal tippként (duplikált kulcsnál a tipp
  dönt), tömbelemnél/NDJSON-sornál index. Egy elöl beszúrt kulcs így nem tolja el a nézetet.
- Mentés: max. **300 kinyitott ág** pre-order sorrendben (`RowModel::expanded_paths`, az eleje mindig
  ős-zárt), a kijelölt sor és a képernyő tetején lévő sor (+ al-sor pixel-eltolás). Költség: áganként
  ~1 gyerek-lekérdezés, memoizálva.
- Kulcskeresés: először a régi hely ±32 környezetében, aztán az elejétől legfeljebb 4096 gyereken.
  Ennél nagyobb objektumban messzire került kulcsot nem keresünk tovább; ilyenkor a szülőnél áll meg.
- **Progresszív:** indexelés közben a „még nem indexelt” rész nem jelent „törölt”-et. Egy csomópont
  gyereklistája akkor végleges, ha lezárt Big konténer, vagy olyan Small, amelynek `start + T` tartománya már
  indexelt. A függő elemre vár (szülő a gyerek előtt), 150 ms-onként újrapróbál, lépésenként 8 ms
  időkerettel. Ami végleg eltűnt, annál a **legközelebbi létező szülőnél** áll meg (az kijelölve, középre görgetve).
- A képernyő teteje a mentett sorhoz horgonyzódik (a fölötte kinyíló ágak nem tolják el). A felhasználó
  első görgetése / kattintása / ugrása után a visszaállítás leáll: a nézetet nem rángatjuk.
- Keresés: az új tartalomban a régi offsetek értelmetlenek → a találatok törlődnek, a kifejezés marad,
  a sáv jelzi, hogy elavultak („Újrakeresés” / Enter). Automatikusan nem keres újra (50 GiB-on ez percekig
  versenyezne az indexelővel a lemezért).

**Tesztek (jv-app 6 → 15):** módosulás-detektálás (méret, csak-mtime, átnevezés, törlés, újralétrehozás);
háttérszál: fókusz nélkül 0 ellenőrzés, változás nélkül 0 ébresztés, változásra pontosan 1, generáció-
izoláció, azonnali leállás; pread F5 külső **átírás** után (elöl beszúrt kulcs → minden ordinal eltolódik:
ágak, kijelölés és a képernyő teteje visszaáll) és külső **hozzáfűzés** után (NDJSON, +500 sor, pozíció
megmarad); törölt cél → legközelebbi szülő; függőben maradás 25 MiB-os, még indexelés alatt álló
fájlon; a 300-as korlát és a görgetésre leálló visszaállítás; a `Source` eldobása feloldja a mappinget.

**Mérés (release, Windows, 2 000 soros NDJSON, pread mód):** F5 újratöltés 11 ms (megnyitás → első sorok
11 ms). CPU tétlenül 20 s alatt: háttérben **0 ms**, fókuszban **0 ms**. Külső hozzáfűzés után a sáv
≤ 1,5 s alatt, háttérből visszatérve a fókuszváltáskor azonnal megjelenik.


## 15. E1: szerkesztés — EditMap, sidecar, szerkesztő mód

Terv és háttér: `docs/EDITING-PLAN.md` (E0), `docs/EDITING-RESEARCH.md`. Az E1-ben a .json-hoz
**nem nyúlunk**: minden módosítás a `<fájl>.jvedit` sidecarba kerül, a logikai nézet a fizikai fájl
fölött áll össze.

**Rétegek (`jv-core/src/edit/`):**

| Modul | Tartalom |
|---|---|
| `pieces.rs` | `PieceTable`: Orig/Add darabok, logikai kezdetek prefix-összege, `Anchor` (`Orig(o)`, `Add(o)`, `End`) ↔ logikai fordítás bináris kereséssel; `logical_floor_orig` kivett bájtra (monoton). Az egymás utáni darabok összevonódnak: a teljes undo bájtra az identitásba tér vissza. |
| `patch.rs` | `StructPatch`: gyerekszám-delták (`ChildDelta`, inkluzív/nem inkluzív szabály), extra checkpointok, overlay-konténerek; `resolve()` minden változás után feloldja őket az aktuális koordinátákra. |
| `map.rs` | `EditMap` + `Txn`: egy tranzakció a splice-t ÉS a szerkezeti tényeket is tárolja (kivett anchorú delták átkötése, kivett checkpointok, overlay-ek), így a redo és a sidecar-újrajátszás nem számol újra semmit. |
| `view.rs` | `IndexView` (konténer-, checkpoint- és `big_at`-lekérdezés logikai koordinátában, `BigLookup` a parsernek) és `EditedSource` (logikai `ByteSource`). Szerkesztés nélkül mindkettő az alapot hívja. |
| `validate.rs` | Szigorú RFC 8259 validátor (iteratív, a toleráns ablak-parsert nem érinti), kulcs-kódolás, NDJSON-sortörés → szóköz. |
| `ops.rs` | Produkciók: `Replace`, `Rename`, `Insert`, `Delete` (JSON-tag / tömbelem / NDJSON-sor); a vázlatot bájtra megtartja (számok, stringek), a behúzást és a `:` utáni stílust a szomszédtól másolja. |
| `sidecar.rs` | `.jvedit`: kétslotos 4 KiB-os fejléc (ujjlenyomat), CRC-s rekordok (`Add`, `Txn`, `Undo`, `Redo`), újrajátszás az első hibás rekordig. |
| `guard.rs` | `BaseGuard`: zár, amíg függő módosítás van. |
| `reader.rs` | `PieceReader: Read` (keresés, export, pipe), `export` (`.tmp` → fsync → rename). |

**A navigáció átállása.** A `nav::Doc` egy `IndexView`-n át látja az indexet (`Doc::with_index`); a
`Doc::new` a régi viselkedés (`IndexView::plain`). A `Skeleton` és a fizikai `Source` (mmap / pread
lapcache) eredeti koordinátában marad, szerkesztés nem érvényteleníti. A `NodeRef::Big(u32)` overlay-t a
felső bittel kódol (`ContainerId`), mert az alap-Vec az indexelés alatt nő.

**Checkpointok szerkesztés után (a lényegi rész):**
- Egy élő eredeti checkpoint logikai ordinálisa `ordinal + D(pos)`, ahol `D(p)` a konténer azon deltáinak
  összege, amelyek pozíciója `< p` (beszúrás), illetve `≤ p` (törlés).
- A kivett (halott) checkpointok kulcsa `ordinal + D_strict(floor)`: a pozíciójukon lévő deltákat nem
  számoljuk. E nélkül két törlés ugyanott a halott kulcsát az előző élő alá vitte, és a bináris keresés
  rossz checkpointot adott (a proptest találta meg; regressziós teszt:
  `two_deletes_at_the_same_point_keep_checkpoint_order`).
- Szerkesztéskor extra checkpoint kerül a szerkesztett / beszúrt gyerekre és a következő testvérre, így a
  C-szabály a módosított környezetben is teljesül. Ha minden korábbi checkpoint halott, a parse a nyitó
  zárójel után indul (E0-teszt).
- Előléptetés: ha egy kis ős logikai span-je ≥ T lesz, vagy a beszúrt érték maga ≥ T konténer, az
  `index_slice` lefut a régió logikai bájtjain, és az eredmény overlay-konténer lesz anchorokkal.

**Sidecar és zár:**
- A sidecar az első érvényes commitnál jön létre. Minden commit / undo / redo azonnal `write` (folyamat-
  összeomlást túlél); a **Ctrl+S** `FlushFileBuffers` (áramkimaradás ellen).
- Ha a függő módosítások elfogynak (mindent visszavontak, vagy „Sidecar elvetése”), a sidecar törlődik,
  és a zár **azonnal** elenged. Egy ezutáni redo új sidecart nyit.
- Megnyitáskor csak metaadattal keresünk (`Fingerprint::quick`, ~0,2 ms). A 64 tartalmi minta CRC-jét csak
  akkor olvassuk be, ha van sidecar.
  - Eltérő ujjlenyomatnál a sidecar **nem alkalmazódik**. Piros sáv: „Sidecar félretétele (.bak)” /
    „Megnyitás nélküle”; addig a szerkesztés tiltott.
  - Sérült farok: az utolsó ép rekordnál csonkolunk.
- `BaseGuard`: **csak olvasási jog**, `FILE_SHARE_READ | FILE_SHARE_DELETE`. Idegen író nem nyithatja meg
  (32); idegen olvasó igen.
  - Az első változat írási jogot is kért. A UI-próba mutatta meg, hogy egy író handle mellett a csak
    olvasási megosztást kérő olvasók is elbuknak (.NET `File.ReadAllText`). Teszt: `foreign_writer_is_blocked_while_readers_work`.
  - Ha a zár nem szerezhető meg (más már írásra tartja), a sidecar ettől még működik, sárga figyelmeztetéssel.

**UI (`jv-app/src/editing.rs`, `edit_ui.rs`):**
- **Alapból olvasó mód.** Az Enter nyit/zár, a Delete/Insert nem csinál semmit, nincs sidecar, nincs zár.
  A „✏ Szerkesztés” gomb / **Ctrl+E** vált. Ha megnyitáskor érvényes sidecar van, automatikusan
  szerkesztő módba lép (az állapotsor jelzi).
- Szerkesztő módban: Enter / F2 / dupla katt (skaláron) → vázlat-ablak (kulcs + érték, élő validálás sor:oszlop
  hibával, Ctrl+Enter mentés); Insert = új elem utána; Shift+Insert = új elem a konténer elejére;
  Delete = törlés; Ctrl+Z / Ctrl+Y (Ctrl+Shift+Z); a műveletek a jobb gombos menüben is.
- Narancs sáv, amíg csak a sidecarban vannak módosítások: „● N nem véglegesített módosítás (Sidecar) — A
  lemezen lévő .json még változatlan. [Véglegesítés a .json-ba] [Exportálás…] [Sidecar elvetése…]”.
  - A Véglegesítés az E1-ben letiltott, tooltippel: teljes másolat nélkül még nincs mit tennie.
  - Az elvetés megerősítést kér, utána a nézet-visszaállítással újranyit.
- Export háttérszálon (`catch_unwind`, progress, megszakítható), az eredeti fájlra nem engedi.
- CLI: `jsonviewer FÁJL --export KI|-` (a `-` = stdout; a GUI-alrendszerű release exe-ből is működik,
  PowerShell-pipeline-ban és `cmd`-átirányítással ellenőrizve).
- Szerkesztés után az offset-függő `refs` cache eldobódik, a `RowModel::splice_children` igazítja a
  kinyitott ágakat, a keresési találatok elavultként jelölődnek.

**Szerkeszthetőség:**
- Csak teljesen indexelt értéket lehet szerkeszteni.
- A nyitott nagy szülőbe beszúrni szabad: a delta relatív.
- NDJSON-ban a fájl végére csak kész index mellett lehet fűzni.
- A JSON egyetlen gyökérértéke átírható, de nem törölhető, és a gyökér mellé nem szúrható be új érték.

**Tesztek (91 → 112):**
- Fő orákulum-proptest: véletlen szerkesztés-sorozatok JSON-on (tömör / pretty) és NDJSON-on, mmap és pread
  módban, kis T/C-vel (nagy konténer, checkpoint, előléptetés is). Ellenőrzi:
  - a teljes fa és minden érték-bájt `locate`-je ≡ a materializált bájtok friss indexe;
  - a materializált bájtok hibátlan JSON-t adnak;
  - minden undo-lépés bájtra a korábbi állapotot adja, a végén az identitást;
  - a redo és a sidecar-újrajátszás ugyanazt adja.

  4 000 esettel is lefuttatva, eltérés nélkül.
- További tesztek:
  - `PieceTable` ⇔ naiv modell;
  - validátor ⇔ `serde_json` (a tartományon kívüli számot az RFC megengedi, a serde nem — ott nem orákulum);
  - sidecar minden bájtpozícióban csonkolva / rontva;
  - ujjlenyomat azonos méretű átírásra;
  - zár-megosztási mátrix.
- App-szint: életciklus mmap és pread módban (olvasó mód: nincs zár; első commit: sidecar + zár; teljes undo:
  törlés + azonnali elengedés; redo + újranyitás: visszajátszás; elvetés). Továbbá: ütközés + félretétel,
  NDJSON-sorok igazítása + export + keresés a logikai tartalomban.

**Mérés (release, Windows 11):**

| `benches/editmap.rs` (64 MiB JSON, egyenletesen szórt értékcserék) | identitás | 1 001 darab | 10 001 darab |
|---|---|---|---|
| egy `anchor()` / `logical()` fordítás | — | 8,7 / 8,5 ns | 14,7 / 11,2 ns |
| `children(nagy tömb, 50)` — egy görgetési képkocka magja, mmap | 82 µs | 122 µs | 131 µs |
| ugyanez pread (zajos) | 303 µs | 232 µs | 355 µs |
| 704 KiB-os ablak darabhatáron át, mmap / pread | 5,6 ns (zero-copy) / 15 µs | — | 20 µs / 135 µs |
| 16 MiB-os vázlat validálása | 17 ms (939 MiB/s) | | |

- A kritérium (görgetési többlet < 1 ms 10 000 darabnál) teljesül: a legrosszabb többlet ~50 µs.
- A `measure.ps1` (meleg cache, két futás) szerint az E1 a zajon belül van:
  - az **E1** a „megnyitás → első sorok” mérőszámban 6–7 / 18–21 / 14–17 / 18–19 ms (tiny / JSON 1 GiB /
    NDJSON 1 GiB / JSON 5 GiB);
  - az **`e816abf`** (F5) build ugyanebben a munkamenetben 7 / 19 / 15 / 19 ms;
  - görgetés p95: 0,17–0,21 / 0,71–0,80 / 0,71–0,77 / 0,74–0,80 ms;
  - az index ideje és a WS (85–100 MiB index után, ~122–128 MiB csúcs) nem változott.
- A §13-hoz képesti +4–7 ms a „megnyitás → első sorok”-ban az F5-ös commitból jött. Az oka (időbélyeges
  nyomkövetéssel kimérve): az eszköztár „🔄” (majd az E1 „✏”) emojija az **első képkockán** rendszer-
  emojifontot töltött be (`system_fonts`, hiányzó glif), ez 3–6 ms; a megnyitás maga (Source, formátum-
  felismerés, sidecar-keresés, első index-delta) változatlan. Javítás: emoji nélküli eszköztár-feliratok.
  Utána (két futás): **3–4 / 15 / 10–11 / 12–14 ms** — ismét a §13 szintjén.

**Eltérések az E0-tervtől:**
- 1 MiB fölötti vázlatot nem worker validál, hanem mentéskor szinkronban fut (16 MiB = 17 ms).
- A szerkesztőbe legfeljebb 256 KiB-os érték töltődik be. Az egui szövegmező minden leütésnél újratördel,
  nagyobb értéknél ez érezhetően lassú lenne. Fölötte csak csere vagy törlés.
- A kulcs átnevezése és az érték cseréje egy ablakból két tranzakció (két undo-lépés).
- Overlay-checkpointokban lineáris a keresés (konténerenként ≤ span / C elem).

**Ismert korlátok (E2-re):**
- A Véglegesítés még nincs; a .json módosításához export kell. *(E2-ben megoldva: 16. fejezet.)*
- Az add buffer memóriában él (vázlatonként ≤ 16 MiB).
- Undo-előzmény a sidecarban marad, amíg el nem vetik / vissza nem vonják. Tömörítés még nincs.
- Unixon a zár csak tanácsadó jellegű lehetne; ott a jv-watch eltérés-jelzése és a sidecar-ujjlenyomat véd.


## 16. E2: helyben írás a .json-ba (A és D osztály) undo-naplóval

Kód: `jv-core/src/edit/inplace.rs` (terv, napló, írás, visszagörgetés, commit), `map.rs::materialize`,
`sidecar.rs` (2-es formátum), `jv-app/src/editing.rs::commit_in_place`. A „Véglegesítés a .json-ba” gomb
és a **Ctrl+S** (szerkesztő módban, kész indexnél) ugyanezt indítja.

**Mi íródik helyben (osztályozás piszkos szakaszonként).** Szakasz = két egymást követő eredeti darab
közti maximális nem-identitás futam: eredeti rés `[a, b)` → logikai tartalom `L`.

| Eset | Feltétel | Fizikai írás |
|---|---|---|
| A / D-csere / D-törlés | `len(L) ≤ b − a` | `L` a rés elejére, a maradék `0x20`. Ha a rés után a sorban csak egy vessző és whitespace áll az LF-ig, a vessző `L` mögé költözik, a kitöltés az LF elé (`"x",␠␠␠\n`). Zárójel sosem mozdul. |
| Fájlvég (D-append, utolsó NDJSON-sor törlése, fájlvégi csere) | `b` = fájlvég | `L` az `a`-ra, `set_len(a + len(L))` |
| Marad a sidecarban | hosszabb lett középen | — (E3: whitespace-kölcsönzés / farok-eltolás); a jelentés JSON Path-szal mondja meg, mi maradt és miért |

NDJSON-törlés középen: a rekord **és az LF-je** szóköz lesz (nincs üres sor), a szóközök a következő sor
elejéhez tapadnak; egy későbbi törlés a sor eleji whitespace-t is viszi (különben csak-szóköz sor
maradhatna). A szomszéd sor a kitöltéssel együtt legfeljebb 16 MiB. Egy véglegesítés pre-image-ei
legfeljebb 64 MiB-ot tesznek ki; ami nem fér bele, a következő véglegesítéssel megy.

**A commit lépései és a crash-védelem:**
1. Terv; az érintett, 4 KiB-ra igazított blokkok pre-image-e és a post-image CRC-je **`Intent` rekordként a
   sidecarba**, `FlushFileBuffers`. Csak ezután nyúlunk a .json-hoz.
2. A leképezés leválasztása: a `Mmap` egy `jv-unmap` szálon szűnik meg (csökkenő fájlméretnél
   megvárjuk — Windows leképezett fájlt nem csonkol, 1224). A saját írás alatt nincs élő mmap-szelet.
3. **Írási jog rés nélkül:** a `BaseGuard` (csak olvasási jog, írási megosztás nélkül) saját magunkat is
   kizárná, ezért elengedjük, és **azonnal** RW-handle-t nyitunk `FILE_SHARE_READ | FILE_SHARE_DELETE`
   megosztással. Ha a résben idegen író nyitotta meg a fájlt, ez 32-vel elbukik; ha a résben valaki írt,
   a hossz- és pre-image-ellenőrzés bukik. Mindkét esetben **nem írunk**, a szándék kikerül a naplóból,
   a zár és a leképezés visszaáll (teszt: `foreign_writer_blocks_commit_without_writing`).
4. Írás, hossz-igazítás, `FlushFileBuffers`; új ujjlenyomat.
5. **Commit-pont:** a sidecar atomi cseréje (`.tmp` → flush → rename) a megmaradt függő állapot
   pillanatképével (`Snapshot` rekord, új alapfájl-ujjlenyomattal) — vagy, ha nem maradt függő
   módosítás, a sidecar törlése (a zár ekkor végleg elenged).
6. Új leképezés a UI-szálon (a mód — mmap / pread — megmarad), a zár vissza (ha maradt függő).
7. A változásfigyelő a commit idejére leválasztva, utána az új ujjlenyomattal figyel tovább: a saját
   írás nem „külső változás” (teszt: `commit_writes_in_place_and_releases_the_lock`).

Ha a folyamat a 4–5. lépés között hal meg, a sidecar a régi tranzakciókat és a szándékot tartalmazza.
A következő megnyitás **a `Source` (és a leképezés) előtt** visszaírja a pre-image-eket (idempotens),
levágja a szándékot, és — ha a tartalom (méret, azonosító, minták) a régi — frissíti a fejléc mtime-ját.
A .json a régi, a módosítások a sidecarban: adat nem vész el (teszt: `crash_during_write_is_rolled_back_on_open`,
fél blokknyi írás után 0., 1., 2. blokknál „összeomolva”).

**A logikai nézet a commit után (újraindexelés nélkül).** A beírt régió eredeti darabbá olvad vissza (a
kitöltéssel együtt: a logikai nézet bájtra a lemez), a régi Skeleton viszont még a régi tartalmat írja le:
- `StructPatch.epochs` (E2-ben még `stale`): véglegesítésenként a felülírt eredeti tartományok — az ottani
  Skeleton-konténerek / -checkpointok érvénytelenek (az `IndexView` halottnak veszi őket); E3 óta egy
  korszak a B osztályú régió-relokációkat is tartalmazza (17. fejezet);
- a beírt szakaszok tényei a `committed_*` vektorokba, overlay-jeik a `frozen`-be kerülnek (csak a
  munkamenetben élnek); a Skeleton checkpointjaira `D_összes`, a függő extrákra / overlay-kre `D_függő`
  hat. Átkerüléskor a bázisokat normalizáljuk, hogy a logikai ordinálisok ne változzanak;
- a konténer-azonosító az alap-konténer **kezdőoffsetje** (`ContainerId::Base(u64)`, sidecar 2-es
  formátum): a függő tények egy újranyitás (friss index) után is ugyanarra a konténerre mutatnak.
  Befagyott overlay tény-kulcsa is a kezdőoffsetje — újranyitáskor ott lesz a natív nagy konténer;
- egy befagyott overlay-en belüli újabb szerkesztés a konténert újraindexeli (függő overlay lesz,
  a sidecarba is), különben újranyitáskor egy logikailag nagy konténer kicsinek látszana.

**UI:** a narancs sávban aktív „Véglegesítés a .json-ba” (tooltipben az ok, ha épp nem lehet: indexelés,
export, ütközés). Sikernél az állapotsor: „Mentve helyben: N szakasz, X B (Y ms, 0 GB másolás)”; ami a
sidecarban maradt, azt a sáv második sora JSON Path-szal és okkal sorolja fel. Teljes véglegesítés után
a sidecar törlődik, a zár feloldódik. A véglegesítés előtti lépések egyenként már nem vonhatók vissza (a
napló pillanatképpé tömörül); a „Sidecar elvetése” a megmaradt függő módosításokat dobja el, a már
beírtakat nem érinti.

**Tesztek (E2):**
- Fő orákulum-proptest kibővítve: véletlen szerkesztések **közben véletlen véglegesítésekkel**, JSON
  (tömör / pretty) és NDJSON, mmap és pread. Minden véglegesítés után:
  - a logikai tartalom értéke nem változott;
  - a lemez érvényes JSON / NDJSON, teljes véglegesítésnél bájtra a logikai nézet;
  - a munkamenetbeli navigáció (régi Skeleton + véglegesített tények) ≡ friss index;
  - újranyitva (friss index + a sidecar pillanatképe) ugyanaz.
- Célzott tesztek: vessző-áthelyezés az LF elé; NDJSON-törlés középen / az utolsó sor csonkolással /
  fájlvégi hozzáfűzés; hosszabb érték a sidecarban marad, a többi beíródik; összeomlás írás közben →
  visszagörgetés; idegen író → nem írunk; regressziók (két törlés ugyanott, halott overlay-checkpoint,
  függő szerkesztés újranyitás után).
- App: helyben írás mmap és pread módban, a fájlhossz változatlan, a zár feloldva, nincs külső-változás
  jelzés, a mód megmarad, újra szerkeszthető; a növekedés JSON Path-szal jelentve, újranyitáskor a
  sidecarból jön.

**Mérés (release, Windows 11, meleg cache):**
- Helyben mentés egy 1 GiB-os JSON-on (pread mód, egy rövidülő érték, a UI állapotsora szerint):
  **8,3–10,8 ms**, a fájl hossza változatlan, 0 bájt másolás. Ez tartalmazza a napló flush-ét, az
  írást, a `FlushFileBuffers`-t, az új ujjlenyomatot és a sidecar törlését. A kézi UI-próba (1 GiB-os
  másolat) a sidecar eltűnését a `Ctrl+S` után ~2 ms-on belül látta.
  - Mérési csapda: egy frissen másolt fájl lapjai még piszkosak a cache-ben, ilyenkor a commit
    `FlushFileBuffers`-e az egész másolatot kiírja (másodpercek). Valódi használatban ez nem jellemző.
- `benches/editmap.rs`, `children(…, 50)` mmap-en: 85 / 142 / 146 µs (identitás / 1 001 / 10 001 darab).
  Az E1 értékei 82 / 122 / 131 µs voltak; a többletet a tartós konténer-azonosító és a felülírt-tartomány
  ellenőrzés adja. Az 1 ms-os kritérium továbbra is bőven teljesül.
- `measure.ps1` (két futás): első sorok 3–4 / 13–14 / 10–11 / 12–15 ms, görgetés p95 0,14–0,80 ms, WS a
  §13–15 szintjén. Szerkesztés nélkül az E2 nem lassít.

**Ismert korlátok / nincs benne (E3-ra és később):**
- B és C osztály (hosszabb lett érték a fájl közepén): E2-ben a sidecarban maradt — E3 óta lásd a
  17. fejezetet.
- Az opcionális NDJSON „törlés + új verzió a fájl végére” mód nincs megvalósítva (sorrendet változtat;
  csak fájlonkénti explicit opt-inként lenne értelmes).
- Egy véglegesítés után a megmaradt függő módosítások egyenként már nem vonhatók vissza (pillanatkép).
- A memóriabeli Skeleton sorszám-táblája (`line_table`) a helyben írás után a hibák sorszámában egy-két
  sorral eltérhet (LF-et blankoló NDJSON-törlés), a következő újranyitásig.
- A NDJSON-törlésnél a következő sor elejére tapadó szóközök a sorra szigorúan szűrő eszközöknek
  (`^{` regex) szokatlanok lehetnek; a JSON-parserek (Python, Node, serde) elfogadják.

## 17. E3: hosszabb lett értékek a .json-ba — whitespace-kölcsönzés (B), reflink és farok-eltolás (C)

Kód: `jv-core/src/edit/inplace.rs` (`steal`, B a commitban), `patch.rs` (`Epoch`, `Reloc`),
`map.rs::materialize` (relokáció), `shift.rs` (farok-eltolás, napló, meghajtó-becslés), `reflink.rs`
(próba, splice, beiktatás, helyreállítás), `sidecar.rs` (`Shift`, `Step`, `Replace` rekord),
`jv-app/src/finalize.rs` (megerősítő és haladás-ablak, háttérszál), `app.rs::finalize`.

**Mi történik a „Véglegesítés a .json-ba” gombra:**
1. E2 + B osztály helyben (a **Ctrl+S** csak ezt az egy lépést végzi, sosem indít farok-eltolást).
2. Ha maradt hosszabb lett szakasz: **reflink-próba** a fájl könyvtárában (két ideiglenes fájl, egy
   klaszter `FSCTL_DUPLICATE_EXTENTS_TO_FILE`, bájtra ellenőrizve — a fájlrendszer nevét nem nézzük).
   Siker → reflink-splice, kérdés nélkül (nincs nagy írás).
3. Különben a **megerősítő ablak**; farok-eltolás csak az „Indítás” után.

### 17.1 B osztály: whitespace-kölcsönzés helyben

Ha egy szakasz `need = len(L) − (b − a)` bájttal hosszabb lett, a mögötte álló whitespace-ből lopunk:
- feltétel: `need ≤ 64 KiB`, a régió `[a, r1) ≤ 4 MiB`, és nem nyúlik a következő szakaszba;
- lopási sorrend (osztály): korábbi kitöltés (≥ 2 szóköz) → sorvégi szóköz → `\r` a CRLF-ből → `:` utáni
  szóköz → behúzás. **LF és tokenen belüli bájt soha**; két érték-token között 1 bájt mindig marad;
  egy futamon belül a végéről (a következő token elől) lopunk;
- **csak a szakasz saját konténeréből vagy egy őséből** (relatív zárójel-mélység = az eddigi minimum).
  Egy testvér konténer belsejéből lopva az zsugorodna, és a friss indexben „kicsivé” válhatna — a
  hozzá kulcsolt függő tények (sidecar) újranyitáskor gazdátlanok lennének (proptest-regresszió).

A régió egy blokkban íródik, ugyanazzal az E2-protokollal (pre-image-ek `Intent` rekordban, flush,
írás, commit-pont). A fájl hossza nem változik.

**Relokáció a munkameneten belül.** A régi Skeleton a régióban elcsúszott bájtokra mutat. Minden
véglegesítés egy `Epoch { stale, relocs }` korszakot tesz a `StructPatch`-be; `Reloc { a, b, r1, stolen }`:
`[b, r1)`-ben `fwd(o) = o + Δ − |{s ∈ stolen : s < o}|`, ellopott bájt → nincs megfelelője. A
`skel_fwd` / `skel_fwd_floor` / `skel_inv` a korszakokon át fordít a Skeleton-koordináta és a mai
fizikai offset között. Az alap-konténer kulcsa a **mai** fizikai kezdete (`skel_fwd_floor`); a
`materialize` a régi `Base` kulcsú tényeket a relokáción átkulcsolja — a most befagyó overlay-ekét nem
(azok már az új koordinátában vannak; regresszió).

### 17.2 C osztály, gyorsút: reflink-splice (Windows: ReFS / Dev Drive)

Új fájl ugyanabban a könyvtárban (`.jvnew`): a változatlan, klaszterhatáros szakaszok **klónok**
(metaadat), a szakaszok köré klaszterre igazított **híd** fizikailag íródik; a híd végére (a szakasz
`L`-je után, tokenhatáron) annyi szóköz kerül, hogy a következő klón célja is klaszterhatárra essen
(hidanként < 1 klaszter; 4 KiB-os klaszternél ≤ 4 095 B). A farok utolsó, nem teljes klasztere
fizikailag másolódik. Utána: `.jvnew` flush → **commit-pont: `Replace(új hossz)` rekord a sidecarba +
flush** → atomi átnevezés a régire → a sidecar törlése → újranyitás (a nézet megmarad).

Összeomlás: a commit-pont előtt az eredeti érintetlen, az ottmaradt `.jvnew` a következő megnyitáskor
törlődik; utána a megnyitás **előregörget** (átnevezés + sidecar-törlés).

Korlátok: csak Windows. A proptestek egy szimulált, klaszter-igazítást ellenőrző klónozóval futnak;
a valódi blokk-klónt egy ReFS Dev Drive-on élő tesztek és UI-próba igazolja (18.1). Az átnevezés új fájlt tesz a régi helyére:
az eredeti egyedi ACL-je, alternatív adatfolyamai és hard linkjei nem öröklődnek. Linux (XFS / Btrfs
`FICLONERANGE`) és macOS: a próba `None`, ott a farok-eltolás fut.

### 17.3 C osztály, végső út: farok-eltolás megerősítés után

**Terv (`ShiftPlan`).** `p` = az első piszkos eredeti offset, `N` = a régi hossz, `Δ` = növekedés. A
`[p, N)` farok hátulról előre, 64 MiB-os blokkokban íródik a végleges helyére (a cél mindig a forrás
mögött van, a forrás még érintetlen). Mmap nélkül, kizárólagos megnyitással (megosztás nélkül).

**Napló és crash-védelem.** Indulás előtt a terv (darablistával) `Shift` rekordként a sidecarba kerül.
Minden blokk előtt `Step { t0, t1, slot }` rekord + flush. Ha `Δ < blokk`, egy blokk forrása átfed a
céljával (írás közben felülírnánk, amit még olvasni kell): ilyenkor a blokk **előbb a gyűrű-naplóba**
(`.jvshift`, két slot, CRC-s fejléc) íródik flush-sel, és csak utána a helyére — ezért az írási forgalom
**≈ 2 × (N − p)**. `Δ ≥ blokk` esetén nincs átfedés, nincs napló, a megszakadt lépés a forrásából
újraírható (≈ 1 × (N − p)). Megszakadás után a megnyitás **nem** nyitja meg a fájlt (belül
inkonzisztens), hanem a folytatást ajánlja; a CLI-export is elutasítja. Siker után a sidecar és a napló
törlődik, a fájl **újraindexelődik** (eltérés a tervtől: a Skeleton relokálása helyett — az egész farok
elmozdult, a friss index egyszerűbb és 1 GiB-on ~0,6 s).

**Megerősítő ablak** (semmi nem történik, amíg nem választasz):

| Sor | Tartalom |
|---|---|
| Eltolandó farok (N − p) | méret és a fájl hány %-a |
| Fájlméret | régi → új (+Δ) |
| Többlet lemezhely | ≤ Δ + 2 × 64 MiB napló (a végén törlődik), szabad hely; **nincs teljes fájlmásolat** |
| Írási forgalom | `≈ 2 × (N − p) = X (adat + napló)`, ha `Δ < blokk` — külön magyarázattal, miért kétszeres; különben `≈ 1 × (N − p)` |
| Olvasás, becsült idő | meghajtó-típus (`IOCTL_STORAGE_QUERY_PROPERTY`: NVMe / SSD / HDD) × óvatos MB/s, sáv: 40–100 % |

Figyelmeztetések: áramszünet / akku (a naplóból folytatható), a fájl kizárólagosan zárolt és közben
érvénytelen JSON, bezárás-védelem. Gombok: **[Indítás] [Maradjon a Sidecarban] [Mentés új fájlba…]**
(utóbbi az export: a teljes logikai tartalom új fájlba, az eredeti érintetlen). Az „Indítás” letiltva,
ha a szabad hely kevesebb a szükségesnél.

**Futás:** a dokumentum (leképezés, zár, sidecar-író, index) elenged, `jv-shift` háttérszál
(`catch_unwind`; ha egy épp leálló saját szál — `jv-unmap`, keresés — még tartja a fájlt, a
kizárólagos megnyitás `retry_busy`-vel legfeljebb 5 s-ig vár; előtte semmi nem íródik). Modális
haladás-ablak: %, MB/s, hátralévő idő, kész / összes. **Bezárás-védelem:** az ablak bezárása
(`close_requested`) visszavonva (`CancelClose`), helyette „Megvárom / Bezárás mégis” — utóbbinál a
következő megnyitás folytat. Befejezéskor újranyitás a nézet (kinyitott ágak, kijelölés, pozíció)
megtartásával; a változásfigyelő a saját írást nem jelzi.

### 17.4 Navigációs tartalék

Egy véglegesítés kitöltése hosszú whitespace-futamot hagyhat két testvér között; a C-szabály szerint
ott checkpointnak kell állnia. Ha egy újraindexelt (overlay) konténer befagyásakor egy ilyen régi
checkpoint elveszik, a testvér-bejárás eddig megállt. Most a `Doc::skip_gap` lineárisan átlépi a
whitespace-t (és egy vesszőt) a következő értékig: lassabb, de helyes; a következő újranyitás friss
indexe újra checkpointot tesz oda (proptest-regresszió).

### 17.5 Tesztek (E3)

- **Orákulum-proptestek:** a fő E2-proptest (véletlen szerkesztések közben véletlen véglegesítésekkel,
  JSON tömör / pretty, NDJSON, mmap / pread) most a B osztályt is végigjárja (relokáció munkameneten
  belül és újranyitva); farok-eltolás JSON-on és NDJSON-on, blokk ∈ {3, 7, 64, 4096} B (napló / napló
  nélkül), **véletlen „összeomlással”** egy lépés közepén (fél blokk írva) és folytatással — a lemez
  bájtra a logikai dokumentum, a friss index ugyanazt a fát adja; reflink-splice szimulált klónnal,
  klaszter ∈ {1, 4, 16, 64, 4096}, E2 előtte / nélküle, **összeomlással a commit-pont után** és
  előregörgetéssel. Futtatás 3000 esettel is (`PROPTEST_CASES=3000`).
- **Célzott:** pretty fájlban a hosszabb e-mail helyben (hossz változatlan, újranyitva is helyes);
  összeomlás a B-régió írása közben → visszagörgetés; napló csak `Δ < blokk` esetén; megszakadt naplózott
  lépés folytatása a gyűrűből; reflink: szinte minden klón, csak a hidak íródnak.
- **App:** pretty fájlban B osztály (nincs sidecar, hossz változatlan); minifikált fájlban a növekedés
  JSON Path-szal jelentve; az ajánlat számai (`N − p`, `≈ 2 × (N − p)`, többlethely, becslés);
  összeomlás → a megnyitás folytatást kér, az export elutasít → háttérszálas befejezés → újranyitás;
  megszakítás nélküli háttérfutás.

### 17.6 Mérés (release, Windows 11)

- **Farok-eltolás, UI-próba** (1 GiB-os NDJSON-másolat a D: kötetén — Seagate HDD, a felismerés
  helyesen „HDD”; minifikált, nincs ellopható whitespace; egy rekord +395 B): az ablak 1024 MiB
  farkat, `≈ 2 × (N − p) = 2,0 GiB` írást és 21–54 s becslést mutatott. A valós futás kb. 8–9 s volt
  (a képernyőképek időzítéséből; a frissen másolt fájl a lapgyorsítótárban volt, ezért gyorsabb a
  becslésnél). A fájl +395 B, 5 060 024 sor, a mintavételezett sorok érvényes JSON-ok, sidecar és
  napló törölve, a nézet (kijelölés) visszaállt. A bezárás-védelem a futás közben a „Megvárom /
  Bezárás mégis” kérdést hozta; a „Maradjon a Sidecarban” ág a .json-t érintetlenül hagyta.
- **`measure.ps1`** (két futás, szerkesztés nélkül): első sorok 3–4 / 13 / 10–11 / 12 ms, görgetés
  p95 0,14–0,74 ms, index 537–541 / 442–453 / 2 282–2 319 ms, WS-csúcs 121–127 MiB — az E2 szintjén.
- **`benches/editmap.rs`**, `children(…, 50)` mmap-en: 89 / 191 / 199 µs (1 / 1 001 / 10 001 darab).
  Ugyanazon a napon a HEAD (E2) egy külön worktree-ben 91 / 208 / 164 µs-ot mért: az E2-fejezet
  85 / 142 / 146 µs-a ma nem jön ki, az eltérés gépállapot / zaj, nem az E3 kódja. Az 1 ms-os
  kritérium bőven teljesül.
- Proptestek **3000 esettel** (`PROPTEST_CASES=3000`, 35 edit-teszt, ~9 perc): zöld. A korábbi
  3000-es körök négy hibát találtak, mind javítva, a magok a `proptest-regressions`-ben:
  befagyó overlay tényeinek téves relokációja; testvér konténerből lopott whitespace (újranyitáskor
  gazdátlan tények); elveszett C-szabály-checkpoint egy kitöltés után (`skip_gap`); és egy verseny:
  a háttérbeli `jv-unmap` még tartotta a fájlt, amikor a farok-eltolás kizárólagosan nyitott —
  `retry_busy` (megosztási hibánál max. 5 s várakozás, csak író művelet előtt).

### 17.7 Ismert korlátok

- Reflink csak Windowson (ReFS / Dev Drive-on élesben igazolva: 18.1).
- A farok-eltolás futás közben nem szakítható meg „szépen” — csak bezárással, ilyenkor a következő
  megnyitás folytatja. A fájl közben kizárólagosan zárolt.
- A becslés durva modell (meghajtó-típus × óvatos MB/s); meleg lapgyorsítótárral a valós idő jóval
  kisebb lehet.
- A B osztály legfeljebb 64 KiB-ot lop egy ≤ 4 MiB-os régióban, csak a saját konténerből / ősből.
- Nincs külön billentyű a teljes véglegesítésre: a Ctrl+Shift+S-t a fejlesztői gépen egy rendszerszintű
  gyorsbillentyű elnyelte (a lenyomás el sem jutott az ablakig), ezért a gomb az egyetlen út.

## 18. E3.2: reflink élesben (ReFS Dev Drive) és egyfájlos hordozható buildek

### 18.1 Reflink valódi ReFS Dev Drive-on (E:, 100 GB)

**Kötet:** ReFS, `DevDrive` címke, **4 KiB-os klaszter** (`Get-Volume … AllocationUnitSize`). A
képesség-próba (`reflink::probe`) itt `Some(4096)`-ot ad — valódi `FSCTL_DUPLICATE_EXTENTS_TO_FILE`.

**Élő tesztek** (`JV_REFLINK_DIR=<könyvtár egy ReFS / Dev Drive köteten>`; beállítatlanul kihagyódnak,
csak Windowson fordulnak):
- `live_reflink_with_real_block_clone`: a reflink-orákulum (véletlen szerkesztések, E2 előtte /
  nélküle, összeomlás a commit-pont után, mmap / pread) **valódi blokk-klónnal**, 64 eset; 7 ×
  futtatva, mind zöld;
- `live_reflink_large_file_clones_almost_everything`: ~3,6 MB-os JSON, **nem klaszter-többszörös
  hosszal** (részklaszteres farok), mmap és pread: a klón a fájl szinte egésze, a fizikai írás
  ≤ 4 klaszter, a beiktatás és az újranyitás után a tartalom értékre egyezik.

**UI-próba 1 GiB-os fájlokon** (release exe, a „Véglegesítés a .json-ba” gombbal):

| Fájl | Mód | Szerkesztés | Eredmény |
|---|---|---|---|
| minifikált NDJSON, 1 073 741 880 B | pread | 1. rekord +~420 B | reflink, **megerősítő ablak nélkül**; a fájl +4 096 B (a hídvégi kitöltés a klaszterhatárig); 5 060 024 sor, a mintasorok érvényesek |
| minifikált JSON-tömb, 1 073 741 881 B | **mmap** | `[1]` +~430 B | reflink kérdés nélkül; 5 060 024 elem, az újraindexelés hibátlan, a fej / farok rendben, a nézet (kijelölés) visszaállt |
| ugyanaz, második kör | mmap | `[2]` +~450 B | **„Reflink: 273 ms · 8,1 KiB írás · 1,0 GiB klón”** (splice + flush + commit-pont + átnevezés + újranyitás együtt) |

**Szabad hely** (`Get-Volume E`, előtte → utána): nettó −120 KiB / +61 KiB / +12 KiB — **nincs
dupla másolat**. Megfigyelés: közvetlenül a csere után a szabad hely átmenetileg ~1 GiB-tal kevesebb,
és 6–20 s alatt áll vissza; ugyanez látszik egy sima fájltörlés után is (az 1 GiB-os tesztfájl
törlése után ~20 s-mal állt vissza a kiinduló 105 316 155 392 B-ra). Következtetés: a ReFS a felszabadult
(itt: már csak a régi fájlhoz tartozó) klasztereket késleltetve könyveli vissza; a csere nem foglal
tartósan helyet.

Talált és javított furcsaságok:
- az újranyitás utáni újraindexelés (hideg cache-en ~8 s) haladásjelzője eltakarta a „Mentve
  reflinkkel …” üzenetet → indexelés közben az üzenet is látszik (az elemszám helyén), és a számok
  kerültek előre („Reflink: 273 ms · 8,1 KiB írás · …”);
- ReFS-specifikus hiba (igazítás, `SetEndOfFile`-sorrend, Dev Drive-szűrő) **nem** jött elő: a
  `.jvnew` hossza a klónok előtt be van állítva (`set_len`), minden klón-cél klaszterhatáros, a
  részklaszteres farok fizikailag másolódik.

### 18.2 Egyfájlos, telepítés nélküli buildek

**Windows (kész, mérve).** `.cargo/config.toml`: `+crt-static` (x86_64 és aarch64 MSVC). A
`tools/pe_imports.py` (függőség nélküli PE-import-olvasó, a CI is futtatja) szerint:
- előtte: 29 DLL, köztük `VCRUNTIME140.dll` és 6 db `api-ms-win-crt-*` (UCRT);
- utána: 22 DLL, **csak a Windows részei** (kernel32, user32, gdi32, opengl32, dwrite, combase,
  uiautomationcore, …); `VCRUNTIME` / `api-ms-win-crt-*` nincs.
- Méret: 9 149 440 → **9 324 544 B** (+171 KiB).
- Próba: egyetlen `jsonviewer.exe` egy üres mappában, `PATH=C:\Windows\System32;C:\Windows` mellett,
  `--measure` / `--search` / `--screenshot`: fut, első sorok 4 ms, keresés + ugrás rendben.
- Teljesítmény: A/B (ugyanaz a kód `-crt-static`-kal, felváltva mérve) — index 1 GiB JSON
  562–569 vs 569–574 ms, NDJSON 467–492 vs 464–475 ms, 5 GiB 2 501–2 524 vs 2 555–2 641 ms,
  keresés azonos: **nincs mérhető különbség** (a futások közti szóráson belül).

**Linux és macOS (keresztellenőrizve, nem linkelve).** A `x86_64-unknown-linux-gnu` és az
`aarch64-apple-darwin` target telepítve; mindkettőre `cargo check --workspace --all-targets` és
`cargo clippy --workspace --all-targets -- -D warnings` **tiszta**. Egyetlen lelet volt: a `guard.rs`
teszt-modulja Unixon üres maradt (nem használt import) → a modul `#[cfg(all(test, windows))]`.
A criterion dev-függősége (`alloca`) C-fordítót kér a build scriptben; Windowsról a telepített LLVM
`clang` a keresztfordító (`CC_<target>=clang`, `AR_<target>=llvm-ar` — csak lokálisan, a CI natív
fordítót használ). Linkelés / futtatás nincs (ahhoz a célrendszer libc-je / SDK-ja kellene) — azt a
CI végzi. Amit ellenőriztem:
- minden `windows-sys` / `std::os::windows` használat `#[cfg(windows)]` mögött van, mindegyiknek van
  `#[cfg(unix)]` / `#[cfg(not(windows))]` párja (pozicionált I/O, fájlazonosító, zár, meghajtó-típus,
  szabad hely, reflink-próba → `None`); a `windows-sys` csak `cfg(windows)` függőség;
- az `rfd` explicit `default-features = false, features = ["xdg-portal", "wayland"]` — Linuxon
  XDG-portál (D-Bus, tiszta Rust), **GTK nélkül**;
- az eframe `x11` / `wayland` / `glow` ága a rendszerkönyvtárakat (libxkbcommon, libwayland,
  libX11 / xcb, libEGL / libGL) futásidőben `dlopen`-nel tölti — a bináris link-időben csak a
  glibc-től függ (következtetés a függőségek feature-jeiből; a CI `ldd`-vel ellenőrzi);
- az élő reflink-tesztek és a megosztási hibára váró teszt `#[cfg(windows)]`.

`.github/workflows/release.yml` (tag `v*` vagy kézi indítás): teszt + clippy mindhárom OS-en, utána
- **Windows:** `jsonviewer-windows-x86_64.exe` (`+crt-static`, import-tábla ellenőrzéssel);
- **Linux:** `ubuntu-22.04`-en fordított `jsonviewer-linux-x86_64` (glibc ≥ 2.35; a log kiírja az
  `ldd`-t és a legmagasabb igényelt `GLIBC_` szimbólumot) + **AppImage** (`packaging/linux`,
  `packaging/jsonviewer.png`, `appimagetool` continuous);
- **macOS:** a CI-ból kivéve (a hosztolt macOS-runnerre 10+ percet kellett várni); helyben, saját Macen
  `packaging/macos/build-universal.sh`: `aarch64` + `x86_64` → `lipo` **Universal** bináris és `.app`
  (zip), ad-hoc aláírással
  (`MACOSX_DEPLOYMENT_TARGET=11.0`, bundle ID `io.github.jsonviewer.app`);
- tagnél GitHub Release a fájlokkal.

A workflow-t még nem futtattam. Az action-verziók a GitHub API `releases/latest` szerint (2026-12-01):
`checkout@v7` (v7.0.1), `upload-artifact@v7` (v7.0.2), `download-artifact@v8` (v8.0.2; a hash-eltérés
már hibát ad), `action-gh-release@v3` (v3.0.5, Node 24). Runnerek az `actions/runner-images` README
szerint: `macos-14` már nincs (a macOS-job azóta kikerült a CI-ból), `ubuntu-22.04`
még elérhető, de a GA-képek száma legfeljebb kettő, így a kivezetése várható.

**A hordozhatóság valós korlátai:**

| Platform | Ami egyfájlos | Ami nem az / korlát |
|---|---|---|
| Windows 10+ | a teljes program egy `.exe`, statikus CRT | OpenGL 2+ illesztő kell (`opengl32.dll` a rendszer része; RDP / VM alatt a szoftveres GL lassú lehet); SmartScreen figyelmeztet aláíratlan exe-re |
| Linux | egy ELF, link-időben csak glibc | **glibc ≥ a build-gépé** (22.04 → 2.35; musl-lel teljesen statikus lehetne, de az OpenGL / X11 / Wayland `dlopen` musl alatt nem működik); futásidőben kell X11 vagy Wayland, libxkbcommon, libEGL / libGL (minden asztali disztróban ott van); a fájl-dialógushoz egy XDG-portál szolgáltatás (`xdg-desktop-portal`) |
| macOS 11+ | Universal bináris / `.app` | csak rendszer-frameworkök (AppKit, OpenGL — utóbbi elavult, de működik); **Gatekeeper**: ad-hoc aláírással a letöltött app karanténba kerül (jobb klikk → Megnyitás, vagy `xattr -d com.apple.quarantine`); zökkenőmentes indításhoz Developer ID-aláírás + notarizálás kell |
