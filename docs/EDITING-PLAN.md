# Szerkesztés és írás — E0 terv (E1–E3)

Alap: `docs/EDITING-RESEARCH.md` (4 rétegű hibrid), kód: `e816abf`. Jelölés: **[KÓD]** = a repóból
olvasva / teszttel ellenőrizve; **[TERV]** = javaslat; **[BECSLÉS]** = nem mért.

## 0. Röviden

- A Skeleton és a fizikai `Source` érintetlen marad. Fölöttük egy `EditMap` ül: darablista és
  szerkezeti folt. A `nav::Doc` egy `IndexView`-n keresztül látja az indexet, és egy `EditView`-n
  (`ByteSource`) keresztül a bájtokat. Szerkesztés nélkül mindkettő identitás.
- Minden commit azonnal a `.jvedit` sidecarba kerül (append). A `.json` az E1-ben érintetlen.
- Az E2 helyben ír (A és D osztály) undo-naplóval. Az E3 hozza a B osztályt, a reflinket és a
  figyelmeztetéssel indított farok-eltolást.
- **Pontosítás a specifikációhoz (E3):** a farok-eltolás valóban nem igényel második fájlt, és az
  extra lemezhely tényleg csak a növekedés. A crash-biztos változat viszont az átfedő chunkokat
  naplózza, így ha Δ < chunk, az írási forgalom **≈ 2 × (N − p)**. Ezt a megerősítő ablaknak ki
  kell írnia (lásd 8.3).

## 1. Az E0 kérdéseire adott válaszok

| Kérdés | Válasz | Hely |
|---|---|---|
| Indítható-e a `parse_siblings` közvetlenül a `{` / `[` után (ha a 0. gyerek checkpointja törölt)? | **Igen.** A `FirstOrClose` állapot átugorja a whitespace-t. Üres konténer: `Complete`, hiba nélkül. Szóközzel kitöltött („helyben törölt”) tagok és NDJSON-sorok fölött is hibátlan. **Vesszőről indítva viszont `ExpectedValue` hibát ad**, ezért a fordítás sosem indíthat elválasztóról. Overlay-checkpoint **nem kell**: halott checkpoint esetén az előző élő checkpoint, végső esetben a `start + 1` a 0. ordinálissal. | `window/mod.rs:653-870`; teszt: `window/tests.rs` `siblings_can_start_right_after_open_bracket_and_over_blanked_members` **[KÓD, zöld]** |
| A C-szabály (ablakon belül át nem pásztázható gyerek után checkpoint) túléli-e a törlést? | Igen. Helyben törlésnél a távolságok nem változnak; sidecaros törlésnél csak rövidülnek. A `nav` a `Budget`-megállásnál `checkpoint_exactly(ord)`-ra ugrik, ez logikai ordinálissal fordítva működik. | `nav.rs:59-66, 211-220` [KÓD] |
| `index/parallel.rs` | A szerkesztés nem érinti, mert a builder csak eredeti térben fut. Egyetlen érintkezés: `apply_stage2 → add_lines` (a `line_table` formátumváltása). | `parallel.rs:216-273`, `builder.rs:167` [KÓD] |
| `tree.rs` / `doc.rs` | A `refs: HashMap<útvonal, NodeRef>` a `NodeRef::Small(offset)` miatt offset-függő, ezért szerkesztéskor eldobandó (lustán újraépül). A sor-cache `version`-kulcsos, a `version++` elég. A `parent_kind` logikai offsettel olvas, az `EditView`-n át helyes. | `doc.rs:54, 63, 248-259, 388-403` [KÓD] |
| `line_table` fogyasztói | Egyetlen fogyasztó: a hibalista sorszáma (`app.rs:714`). A stride-kulcsos tábla helyben írást (Δ = 0) túlél; a farok-eltolást nem. | `skeleton.rs:112-131` [KÓD] |

További tények, amelyek alakítják a tervet:

- **mmap és darabhatár.** mmap módban a `Source::window` a teljes fájlt adja (`source.rs:258-268`), a
  `Bytes::window(data, base, file_len)` pedig tetszőleges bázist kezel (`bytes.rs:26-32`). Így az
  `EditView` egy darabon belül másolás nélkül, átbázisolt szelettel szolgál ki. Darabhatáron
  átnyúló ablaknál ≤ 704 KiB-ot másol (`nav.rs:78-80`).
- **A `Source` nem `Send`** (`Rc`/`RefCell` a pread-cache-ben, `source.rs:32-43`). Az E2 worker-szálas
  unmapjéhez a `Mmap`-et ki kell emelni belőle (`Source::detach_map() -> Option<Mmap>`).
- **Keresés.** A `search_reader_with<R: Read>` (`search.rs:118`) olvasóval dolgozik. A logikai
  keresés így csak egy `PieceReader: Read`, a kereső magja nem változik.
- **Stdout-pipe.** Release-ben `windows_subsystem = "windows"` (`main.rs:2`). Átirányított stdout
  esetén az örökölt handle várhatóan működik [KÖV., E1-ben ellenőrzendő]. Ha nem, egy külön,
  konzolos `jv-export` bin kell.
- **Függőségek.** A `windows-sys 0.61.2` és a `crc32fast` már ott van a `Cargo.lock`-ban
  (tranzitívan). Közvetlen függőségként új letöltést nem hoznak. A `reflink-copy` csak az E3-ban
  kerül be.
- **Doksi-adósság.** A kutatás által jelzett ellentmondásokat (`line_stride` 1 MiB, T = 256 KiB,
  `Root` kind) az E1 ARCHITECTURE-frissítése javítja.

## 2. Modulok

| Modul | Crate | Felelősség | Fázis |
|---|---|---|---|
| `edit/anchor.rs` | jv-core | `Anchor` (eredeti vagy add-buffer koordináta) | E1 |
| `edit/pieces.rs` | jv-core | `PieceTable`: darablista, prefix-összegek, logikai ↔ anchor fordítás, splice | E1 |
| `edit/patch.rs` | jv-core | `StructPatch`: elavult tartományok, overlay-konténerek, gyerek-delták, relokációk | E1 (relokáció: E3) |
| `edit/view.rs` | jv-core | `EditView: ByteSource`, `IndexView` (+ `BigLookup`), `PieceReader: Read` | E1 |
| `edit/validate.rs` | jv-core | Szigorú RFC 8259 validátor a vázlatokhoz (a toleráns ablak-parsert nem érinti) | E1 |
| `edit/ops.rs` | jv-core | Produkciók: érték csere, kulcs átnevezés, beszúrás, törlés, NDJSON-sor; `Txn`, undo/redo | E1 |
| `edit/sidecar.rs` | jv-core | `.jvedit` formátum, ujjlenyomat, írás/újrajátszás, csonkolás | E1 (+E2/E3 rekordok) |
| `edit/guard.rs` | jv-core | `BaseGuard`: az alapfájl `FILE_SHARE_WRITE` nélküli handle-je, egyben író handle | E1 |
| `edit/inplace.rs` | jv-core | A/D osztály: piszkos szakaszok, padding, undo-napló, helyreállítás | E2 |
| `edit/slack.rs` | jv-core | B osztály: lopási sorrend, régió-újraírás | E3 |
| `edit/reflink.rs`, `edit/shift.rs` | jv-core | C osztály: képesség-próba + splice; farok-eltolás haladási naplóval | E3 |
| `index/skeleton.rs` | jv-core | `line_table` → `Vec<LineMark>`; `Skeleton::rebase` (E3) | E1 / E3 |
| `rows.rs` | jv-core | `RowModel::splice_children` | E1 |
| `edit_ui.rs` | jv-app | Vázlat-szerkesztő, narancs sáv, export-párbeszéd, E3-ban megerősítő ablak és progress | E1–E3 |

## 3. Adatstruktúrák (E1)

```rust
// edit/anchor.rs — tartós pozíció: soha nem mozdul, a logikai offset belőle számolódik.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Anchor { Orig(u64), Add(u64) }

// edit/pieces.rs
#[derive(Clone, Copy, Debug)]
pub struct Piece { pub buf: Buf, pub start: u64, pub len: u64, pub nl: u64 } // Buf = Orig | Add
pub struct PieceTable {
    pieces: Vec<Piece>,
    lstart: Vec<u64>,     // logikai kezdet (prefix-összeg); partition_point → O(log P)
    nl_before: Vec<u64>,  // '\n' prefix-összeg (logikai sorszám)
    orig_ix: Vec<u32>,    // az Orig darabok indexei — eredeti offset szerint MONOTON (v1: nincs mozgatás)
    add_ix: Vec<u32>,     // az Add darabok indexei add-offset szerint rendezve
    len: u64,
}
impl PieceTable {
    pub fn identity(file_len: u64) -> Self;               // 1 Orig darab; gyors út: is_identity()
    pub fn anchor(&self, l: u64) -> Anchor;               // logikai → anchor
    pub fn logical(&self, a: Anchor) -> Option<u64>;      // None: a bájt törölve
    pub fn logical_floor(&self, a: Anchor) -> u64;        // törölt → a törlés helye (monoton kulcs)
    pub fn splice(&mut self, at: u64, remove: u64, insert: &[Piece]) -> Vec<Piece>; // → kivett darabok
}

// edit/patch.rs — minden, amiben a logikai szerkezet eltér a Skeletontól.
pub struct StructPatch {
    /// Eredeti tartományok, amelyekről a Skeleton már nem mond igazat (rendezett, összefésült).
    /// E1-ben = a kivett Orig tartományok; E2-ben a helyben felülírtak is ide kerülnek.
    stale: Vec<Range<u64>>,
    overlay: Vec<OverlayContainer>,
    child_delta: Vec<ChildDelta>,            // konténerenként, logikai pozíció szerint rendezve
    relocations: Vec<(u64, u64)>,            // E3/B: régión belül elcsúszott anchorok (régi → új)
}
pub struct OverlayContainer {               // előléptetett kis konténer vagy nagy beillesztés mini-indexe
    pub start: Anchor, pub last: Anchor,     // last = a záró zárójel (end = logical(last) + 1)
    pub kind: ContainerKind, pub child_count: u64, pub parent: ContainerId,
    pub checkpoints: Vec<(Anchor, u64)>,
}
pub struct ChildDelta { pub container: ContainerId, pub at: Anchor, pub delta: i64 }
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ContainerId { Base(u32), Overlay(u32) }
// A NodeRef::Big(u32)-ben: overlay = 0x8000_0000 | k. Az alap-Vec az indexelés alatt nő, ezért
// az „index ≥ alaphossz” séma ütközne.

pub struct EditMap {
    pub pieces: PieceTable,
    pub add: Vec<u8>,                        // append-only add buffer (v1: memóriában, ≤ 256 MiB)
    pub patch: StructPatch,
    undo: Vec<Txn>, redo: Vec<Txn>,
    pub version: u64,
}
pub struct Txn {
    pub seq: u64, pub at: u64, pub removed: Vec<Piece>, pub inserted: Vec<Piece>,
    pub patch: PatchDelta,                   // gyerek-delták, új overlay, új stale tartományok
    pub rows: RowSplice,                     // { parent_path, at_ordinal, removed, inserted }
    pub label: String,                       // „$.users[5].email átírva”
}

// edit/view.rs
pub struct EditView<'a> { src: &'a Source, map: &'a EditMap }      // impl ByteSource
pub struct IndexView<'a> { skel: &'a Skeleton, map: Option<&'a EditMap> } // impl BigLookup
// container(id) → CView { start, end, child_count, kind } logikai értékekkel;
// checkpoint_for_ordinal / _for_offset / _exactly: bináris keresés az EREDETI checkpoint-Vec-en,
// monoton fordított kulccsal (ordinal + Σdelta, illetve logical_floor), majd visszalépés a halott
// bejegyzéseken. Egy érték-szintű commit szülőnként legfeljebb 1 checkpointot öl meg, így a
// visszalépés O(szerkesztések).

// index/skeleton.rs — explicit párok a stride-kulcs helyett (50 GB-nál +0,4 MB) [BECSLÉS].
pub struct LineMark { pub offset: u64, pub newlines_before: u64 }
```

**`nav::Doc` átállása.** `Doc<'a, S> { src: &S, ix: IndexView<'a>, budget }`. A `skel.container(..)`,
`big_at`, `checkpoint_*` és `BigLookup for Skeleton` hívások mind az `IndexView`-n mennek át.
`map = None` esetén minden ág identitás. A regressziót a `measure.ps1` és a meglévő benchmark méri.

**`ByteSource for EditView`.** Ha `[start, start + len)` egy darabon belül van, zero-copy:
`Bytes::window(darab_szelete, logikai_kezdet, logikai_hossz)`. Ha az ablak darabhatáron nyúlik
át, egy `Win::Owned` másolatot ad (≤ 704 KiB, mmap-en is). Identitásnál közvetlen delegálás.

**Fordítási hívások képkockánként.** Egy látható ablak kb. 1–4 `children` hívás, és mindegyik
legfeljebb néhány fordítás (checkpoint + `big_child` gyerekenként). Az 50 látható sorra így
≤ ~200 × O(log P) jut.

## 4. Szerkesztési produkciók (E1)

Minden művelet egy **teljes értéket vagy tagot** cserél egy teljesre, elválasztóival együtt. Így a
lexer-állapot és a mélység a szerkesztés végén ugyanaz, mint előtte. A vázlat a `validate.rs`
szigorú validátorán megy át; a számokat és a stringeket bájtra pontosan megtartjuk (N1 tilos).

| Művelet | Kivett logikai tartomány | Beszúrt bájtok | Szerkezeti folt |
|---|---|---|---|
| Érték cseréje | `[value, value_end)` | a vázlat | régi nagy konténer és utódai `stale`; új nagy érték: overlay mini-index |
| Kulcs átnevezése | `[key, key_end)` | JSON-string | — (duplikált kulcs: kis konténerben tiltás, > 4096 tagnál figyelmeztetés) |
| Beszúrás a k. testvér után | üres, `at = end(k)` | `,` + a k. testvér előtti whitespace + vázlat | szülő: `ChildDelta +1`; sorok: `splice_children(+1)` |
| Beszúrás üres konténerbe | üres, `at = start + 1` | vázlat | ua. |
| Törlés (nem utolsó) | `[start(k), start(k+1))` | — | `ChildDelta −1`; a k. checkpoint halott |
| Törlés (utolsó, k > 0) | `[end(k−1), end(k))` (az előző vesszővel) | — | ua. |
| NDJSON-sor szerkesztése / törlése / hozzáfűzése | a sor értéke / a sor + `\n` / üres a logikai EOF-on | vázlat / — / (`\n` ha kell) + rekord + `\n` | gyökér `ChildDelta` |

- **Mikor szerkeszthető?** Ha a célérték teljesen indexelt (`value_end ≤ indexed_until`). A nyitott
  (`OPEN_END`) szülőbe beszúrni szabad: a delta relatív, az indexelő abszolút `child_count`-ja
  mellé adódik.
- **Előléptetés.** Ha egy kis ős logikai span-je ≥ T, az `index_slice` lefut a logikai bájtjain
  (≤ T + vázlat), és az eredmény overlay-konténer lesz anchorokkal. Ugyanez a mini-index a nagy
  beillesztéshez.
- **`RowModel::splice_children(path, at, removed, inserted)`.** Az `at + removed` feletti ordinálisú
  kinyitott gyerekek eltolódnak, a köztük lévők kiesnek, a `child_count` igazodik. O(kinyitott
  gyerek).
- **Undo/redo.** Az inverz splice a kivett darabokat teszi vissza (hivatkozást, nem bájtot), a folt
  és a sor-splice inverzével együtt. A `refs` cache-t minden commit eldobja.

## 5. Sidecar: `.jvedit` (E1 mag; E2/E3 rekordokkal bővül)

**Hely.** A fájl mellett, `<név>.jvedit` néven. Ha a könyvtár nem írható:
`%LOCALAPPDATA%\jsonviewer\sidecar\<fileid-hex>.jvedit`.

**Fejléc.** Két 4 KiB-os slot (A/B). Mindkettőben `seq` és CRC32 van; a nagyobb `seq`-ű érvényes
slot számít, így a fejléc frissítése sosem marad félkész.

| Offset | Méret | Mező |
|---|---|---|
| 0 | 8 | magic `JVEDIT\0\x1A` |
| 8 | 2 + 2 | formátumverzió (1), flags (pl. NDJSON „törlés + új verzió EOF-ra”) |
| 16 | 8 | `seq` |
| 24 | 8 + 8 | alapfájl mérete, mtime (ns) |
| 40 | 8 + 16 | kötet-sorozatszám + 128 bites FileId (`FILE_ID_INFO`); Unixon dev + ino |
| 72 | 4 × 64 | 64 minta CRC32-je (4 KiB-os minták: első, utolsó, egyenletesen; mintánként, hogy egy saját helyben írás után a nem érintett minták külön ellenőrizhetők legyenek) |
| 4092 | 4 | a slot CRC32-je |

**Rekordok** (8192-től): `[u32 len][u8 kind][payload][u32 crc32(kind ‖ payload)]`.

| Kind | Payload | Fázis |
|---|---|---|
| 1 `AddBytes` | add-offset, bájtok | E1 |
| 2 `Txn` | seq, at, remove_len, beszúrt darab-hivatkozások (`Orig{start,len}` / `Add{start,len}`), `PatchDelta`, `RowSplice`, címke | E1 |
| 3 `Undo` / 4 `Redo` | seq | E1 |
| 10 `InPlaceIntent` / 11 `InPlaceDone` | id, 4 KiB-ra igazított régió, pre-/post-CRC, pre-image / id | E2 |
| 12 `Materialized` | mely tranzakciók kerültek a .json-ba, add → orig leképezés | E2 |
| 20–23 `Shift*` | szándék (p, Δ, N, chunk), journal-slot, haladás, kész | E3 |

**Írás és tartósság.**
- Minden commit azonnal `write` a sidecarba, így egy folyamat-összeomlást túlél.
- A `Ctrl+S` `FlushFileBuffers`-t hív (áramkimaradás ellen); ugyanez történik bezáráskor is.
  Interaktív ütemben ez néhány KB, ms alatt.
- A sidecar az első commitnál jön létre; utána flush (Unixon a könyvtáré is).

**Megnyitás.**
1. Ha van sidecar: fejléc → ujjlenyomat (méret + mtime + FileId + 64 minta).
2. Eltérésnél: **soha nem alkalmazzuk**. Sáv: „A .json megváltozott a sidecar óta. [Sidecar
   félretétele] [Megnyitás nélküle]”.
3. Egyezésnél: újrajátszás az első hibás vagy csonka rekordig, ott csonkolás.

A szerkezeti folt (gyerek-delták, overlay) a rekordban tárolt tény, nem újraszámolt. Így az
újrajátszáshoz nem kell kész index.

**Zár (`BaseGuard`).** Az első committól addig él, amíg a sidecar ki nem ürül (vagy az app be nem
záródik). A handle olvas-ír (ha lehet) és `FILE_SHARE_READ | FILE_SHARE_DELETE` megosztású:
- Külső író nem nyithatja meg a fájlt (32-es hiba). A saját indexelő- és olvasó-handle-ök
  kompatibilisek. Az E2 írásai ugyanezen a handle-en mennek, így nincs saját megosztási ütközés.
- Ha a guard nem nyitható, mert más már írásra tartja: sárga sáv, „Más program írásra nyitva tartja
  a fájlt — a módosítások a sidecarban maradnak, a helyben írás tiltva.”
- Unixon nincs kötelező zár. Ott a jv-watch ujjlenyomat-eltérése piros sávot ad, és a helyben írás
  letiltódik.

## 6. E1 — kivitelezés, tesztek, mérés

**Sorrend (egy commit a végén):**
1. `LineMark` + `RowModel::splice_children`. A meglévő tesztek változatlanul zöldek.
2. `PieceTable` + proptest (véletlen splice-sorozat ⇔ naiv `Vec<u8>`: bájtok, `anchor`/`logical`
   oda-vissza, sorszám).
3. `StructPatch` + `IndexView` + `EditView`, majd a `nav::Doc` átállítása.
   **Fő orákulum (proptest):** véletlen érték-szintű szerkesztések után a `children` / `locate` /
   `child_count` az `EditView + IndexView` fölött ≡ ugyanez a materializált bájtokon frissen
   indexelve. Kis T/C-vel, hogy nagy konténer, checkpoint és előléptetés is előforduljon.
4. `validate.rs` (proptest a `serde_json` ellen) + `ops.rs` + undo/redo.
5. `sidecar.rs`:
   - Teszt: újrajátszás ≡ memóriabeli állapot.
   - Teszt: a farok minden bájtpozícióban csonkolva vagy elrontva → az utolsó ép rekordig áll
     helyre.
   - Teszt: ujjlenyomat-eltérésnél nem alkalmaz.
   - Plusz `BaseGuard` (Windows-teszt: idegen író handle → 32-es hiba).
6. `PieceReader` + export / Mentés másként (worker, `catch_unwind`, `.tmp` → fsync → rename; az
   alapfájlra nem engedi) + CLI: `jsonviewer FÁJL --export KI|-`.
7. UI:
   - Szerkesztés: `Enter`/`F2` szerkeszt, `Insert` beszúr a kijelölt után, `Delete` töröl;
     `Ctrl+Z` / `Ctrl+Y`.
   - Vázlat-szerkesztő élő validálással (a hiba helye aláhúzva).
   - Narancs sáv: „● N nem véglegesített módosítás (Sidecar) — A lemezen lévő .json még
     változatlan. [Véglegesítés a .json-ba] [Exportálás]”. Az E1-ben a Véglegesítés **letiltott**,
     „E2-ben érkezik” tooltippel, mert teljes másolat nélkül még nincs mit tennie.
8. `benches/editmap.rs` + `measure.ps1` + ARCHITECTURE.md 15. fejezet.

**Kötelező mérés (criterion):**
- `anchor()` és `logical()` 1 000 és 10 000 darabbal.
- `children(…, 50)` szerkesztett nagy tömbön, mmap és pread módban.
- 704 KiB-os ablak materializálása darabhatáron át.
- **Kritérium:** a görgetési képkocka többlet-CPU-ja < 1 ms 10 000 darabnál. Szerkesztés nélkül a
  `measure.ps1` számai a §13-hoz képest a zajon belül maradnak.

**Kész, ha:** minden teszt és proptest zöld; a clippy tiszta (nincs `unwrap`/`expect`); tétlenül
0% CPU; a fenti mérések az ARCHITECTURE-ben szerepelnek; egy külön commit készült.

## 7. E2 — helyben írás (A és D osztály)

- **Egység: a „piszkos szakasz”, nem a tranzakció.** Két szomszédos Orig darab közti maximális
  nem-identitás futam: eredeti rés `[a, b)` és logikai tartalom `L`.
  - **A osztály:** ha `|L| ≤ b − a`, az `L` kerül a helyére, a maradék `0x20`. A padding a
    sorban a követő `,` / `}` után kerül az LF elé (a köztes elválasztók balra csúsznak). Ha a
    sorban nincs LF, közvetlenül az érték után.
  - **D osztály:** a sorcsere ugyanígy működik. Törlésnél a rekord és az `\n` szóköz lesz, de csak
    ha a túlélő szomszédos sor ≤ 16 MiB (beállítható). EOF-append: `SetEndOfFile` + írás. Az
    opcionális „törlés + új verzió EOF-ra” a fejléc flagjében él.
- **Ctrl+S menete (egy köteg).**
  1. Feltétel: az indexelés kész, a keresés megszakítva (a találatok elavultként jelölve).
  2. Szakaszonként 4 KiB-ra igazított pre-image (pread a guard handle-en) → `InPlaceIntent`
     (pre-, post-CRC) → **sidecar flush**.
  3. `Source::detach_map()` → az `Mmap` drop-ja worker-szálon (unmap 10–291 ms, [kutatás EXP]).
     Az írás alatt nem él `Mmap`-ből származó szelet.
  4. `watch.unwatch()`.
  5. `WriteFile` szakaszonként a guard handle-en → **base flush** → `InPlaceDone` + `Materialized`
     → új fejléc-slot (új ujjlenyomat) → sidecar flush.
  6. Remap a UI-szálon (≈ 0,1 ms), majd `watch.watch(új stamp)`. Az új generáció miatt a saját
     írás nem vált ki „külső változás” jelzést.
  7. A darablista identitásba olvad vissza. A `StructPatch.stale` megtartja a felülírt
     tartományokat, amíg újraindexelés nem jön.
  8. Állapotsor: „Mentve helyben (X ms, 0 GB másolás)”.
- **Helyreállítás megnyitáskor.** Ha van `Intent` `Done` nélkül, a régió CRC-je dönt:
  - post → kész;
  - pre → nem íródott;
  - egyéb → a pre-image visszaírása + flush, idempotensen.

  A tranzakció mindhárom esetben a sidecarban marad, adat nem vész el. Ha a fejléc-frissítés előtt
  szakadt meg: a FileId és a méret egyezik, a nem érintett minták egyeznek, az érintett régió CRC-je
  pre vagy post → elfogadható.
- **Nem helyben írható** (hosszabb `L`, minifikált, Δ > 0 a fájl közepén): marad a sidecarban, a
  sáv számlálója szerint.
- **Tesztek:**
  - Crash-szimuláció minden lépés után (hibainjektáló író) → a helyreállítás után a .json vagy a
    régi, vagy az új. A sidecar logikai nézete mindkét esetben azonos.
  - mmap → pread → mmap ciklus; jv-watch ön-értesítés nincs.

## 8. E3 — B és C osztály

### 8.1 B osztály (slack-kölcsönzés)

Lopási sorrend a kutatás szerint:
1. korábbi padding;
2. sorvégi szóköz;
3. CRLF `\r`;
4. `:` utáni szóköz;
5. behúzás szintenként.

Az LF és a tokenen belüli bájt soha. A régió ≤ 4 MiB, legfeljebb 64 KiB lopással; a fájlhossz
változatlan, ugyanazzal az undo-naplóval. A régión belüli anchorok elcsúsznak: a
`StructPatch.relocations` régi → új párt kap (≤ ~64 checkpoint + néhány konténer), a darabok pedig
visszaolvadnak. Előtte mintavétel valódi fájlokon (kutatás, 1. nyitott kérdés).

### 8.2 C osztály, gyorsút

Képesség-próba ugyanazon a köteten: ideiglenes fájl, 2 klaszter, egyklaszteres klón a
`reflink-copy` `ReflinkBlockBuilder`-rel. A fájlrendszer nevére nem támaszkodunk. A splice:
- `[0, a)` klón;
- híd: `[a, p)` + új tartalom + régi bájtok s-ig + whitespace B-többszörösre;
- farok klón (ReFS-en < 4 GB/hívás).

Utána flush → rename (`std::fs::rename`, POSIX-szemantika) → `Source` újranyitás →
`Skeleton::rebase` workeren (o → o + cumΔ, a folt beolvasztása, `LineMark`-ok eltolása).

### 8.3 C osztály, farok-eltolás

**Megerősítő ablak** a „Véglegesítés a .json-ba” gombra. Csak akkor jelenik meg, ha sem A/D, sem
B, sem reflink nem alkalmazható. Tartalma:
- az eltolandó farok mérete (N − p_min, pl. „38,4 GB”);
- extra lemezhely: Δ + 128 MiB naplóhely a sidecarban; második fájl nincs;
- **írási forgalom:** (N − p) vagy ≈ 2 × (N − p), ha Δ < chunk (lásd lent);
- becsült idő a meghajtótípusból (`IOCTL_STORAGE_QUERY_PROPERTY` seek-penalty → NVMe / SATA SSD /
  HDD), sávként (pl. „~1–4 perc”), a futás első GiB-ja után pontosítva;
- figyelmeztetés: a .json az eltolás alatt érvénytelen JSON; áramkimaradás vagy bezárás után a
  következő megnyitás a naplóból folytatja; más program közben ne olvassa;
- gombok: **[Indítás] [Maradjon a Sidecarban] [Mentés új fájlba…]**.

**Végrehajtás.**
- mmap nélkül, hátulról előre, 64 MiB-os chunkokban.
- Ha Δ ≥ chunk, a cél nem fedi a még nem másolt forrást: nincs napló, csak `ShiftProgress` rekord
  és flush chunkonként.
- Ha Δ < chunk, a chunk átfedő része (c − Δ bájt) előbb a sidecar kétslotos journal-gyűrűjébe
  kerül. Sorrend: flush → írás → base flush → haladás. Ez fizikai kényszer: flush-sorrend nélkül a
  félig írt chunk forrása másképp nem állítható vissza.
- Progress bar: %, MB/s, hátralévő idő.
- Ablakbezáráskor `CancelClose` + figyelmeztetés. A „Szüneteltetés” chunkhatáron áll meg, és a
  fájl a folytatásig érvénytelen; ezt a gomb mellett ki is írjuk.
- A végén `Skeleton::rebase`.

## 9. Döntések, amelyekhez a jóváhagyásod kell (alapértelmezett javaslattal)

| # | Kérdés | Javaslat |
|---|---|---|
| 1 | Mit csinál a `Ctrl+S`? | Minden commit azonnal a sidecarba íródik (write). A `Ctrl+S` az E1-ben flush, az E2-től flush + A/D helyben írás. A „Véglegesítés a .json-ba” mindent megpróbál (E3: B/C is). |
| 2 | Hol legyen a sidecar? | A fájl mellett, `<név>.jvedit`; `%LOCALAPPDATA%` fallback. |
| 3 | Lehet-e szerkeszteni indexelés közben? | Csak teljesen indexelt értéket. A helyben írás csak kész indexnél. |
| 4 | Zárolás | Az első committól a sidecar kiürüléséig a .json `FILE_SHARE_WRITE` nélkül nyitva: külső szerkesztő addig nem menthet. |
| 5 | NDJSON-vázlat sortörései | A tokenek közti sortörés automatikusan szóköz lesz (csak whitespace változik); a számokhoz és a stringekhez nem nyúlunk. |
| 6 | Vázlatméret | ≤ 16 MiB; 1 MiB fölött a validálás workeren fut. |

## 10. Kockázatok

| Kockázat | Kezelés |
|---|---|
| Az `IndexView` minden nav-hívásba bekerül → regresszió szerkesztés nélkül | Az identitás gyors ága; a `measure.ps1` és a meglévő criterion-benchmark minden fázisban |
| Az overlay-előléptetés és a C-szabály finom hibái (csendben hiányzó gyerekek) | A 6.3 orákulum-proptest kis T/C-vel; torture-fájlok szerkesztés után |
| A sidecar ujjlenyomata saját helyben írás után | Mintánkénti CRC + kétslotos fejléc; crash-injektálásos teszt (E2) |
| A stdout-pipe GUI-subsystemmel | E1-ben ellenőrizzük; ha nem megy, külön konzolos bin |
| A B osztály haszna valódi fájlokon ismeretlen | E3 előtt mintavétel; ha a célfájlok minifikáltak vagy NDJSON-ok, a B elhagyható |
