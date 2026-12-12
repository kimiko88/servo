# SPEC_UIAI_SERVO — UIAI Native, SGBIN, Layout e integrazione con Servo

> **Stato:** specifica architetturale di riferimento per la progettazione e l'implementazione UIAI nel fork Servo.  
> **Revisione:** 1.1 (hardening architetturale e SGBIN v1.1).  
> **Baseline verificata:** branch `main`, commit `3addaad3820d068c5f9512a964785ae9427916b4`, 12 dicembre 2026.  
> **Ambito:** nuovo linguaggio/UI runtime UIAI e relativa pipeline nativa. Questa specifica non ridefinisce né riduce la compatibilità Web di Servo.

I termini **MUST**, **MUST NOT**, **SHOULD**, **SHOULD NOT** e **MAY** sono normativi.

## 0. Regola fondamentale: due pipeline indipendenti

UIAI è un linguaggio e un modello UI autonomo, non una nuova interpretazione globale di HTML o CSS. Le sue regole non devono essere applicate alla pipeline Web tradizionale.

Servo deve mantenere due modalità esplicite e isolate:

| Modalità | Nome logico | Responsabilità |
|---|---|---|
| UIAI nativo | `SgbinFastPath` | Parsing/type checking UIAI, scene graph UIAI, layout UIAI deterministico, SGBIN e rendering nativo tramite le API effettivamente disponibili in WebRender. |
| Web tradizionale | `ServoNativeFallback` | HTML, DOM, CSS, JavaScript, Stylo, Taffy e pipeline di rendering Web già presenti in Servo. |

### 0.1 Selezione della modalità

1. La modalità del documento MUST essere selezionata da un identificatore esplicito e non ambiguo del formato/documento o da un'API esplicita dell'embedder.
2. Il motore MUST NOT scegliere UIAI o HTML mediante euristiche sul contenuto, sniffing ambiguo o tentativi successivi.
3. Il parser UIAI MUST accettare soltanto l'input dichiarato UIAI. Un documento UIAI malformato MUST produrre una diagnostica UIAI, non essere reinterpretato silenziosamente come HTML.
4. Un documento Web tradizionale MUST continuare a seguire la pipeline Servo esistente. Nessuna regola UIAI può rimuovere o cambiare cascade, specificità, ereditarietà, semantica DOM o comportamento CSS.
5. Il passaggio da una modalità all'altra MUST essere registrato nella diagnostica e associato a una causa verificabile.

### 0.2 Fallback e deopt: casi distinti

Sono distinti tre eventi:

- **UIAI fast path:** il documento rispetta il sottoinsieme UIAI ottimizzato e viene elaborato dalla pipeline nativa rapida.
- **UIAI deopt:** un costrutto valido UIAI non appartiene al sottoinsieme con garanzia O(N). Il motore passa a un percorso UIAI generale, semanticamente equivalente, se implementato. La deopt non significa reinterpretare il documento come CSS.
- **Fallback Web esplicito:** il documento o l'embedder dichiara una rappresentazione Web alternativa e autorizza il passaggio a `ServoNativeFallback`. Deve esistere una relazione esplicita e verificabile tra documento UIAI e alternativa Web.

Non sono ammessi fallback silenziosi. In mancanza di un percorso UIAI generale o di un fallback Web esplicitamente autorizzato, il motore deve restituire un errore/diagnostica stabile e non inventare una resa sostitutiva.

## 1. Obiettivi e invarianti

Gli obiettivi UIAI sono:

- Linguaggio dichiarativo indipendente dal modello di cascade CSS.
- Scene graph nativo, tipizzato e con identità stabile a livello logico.
- Formato binario SGBIN validabile e adatto al riuso zero-copy.
- Layout deterministico con garanzia O(N) per un sottoinsieme formalmente delimitato.
- Rendering e compositing integrati con le API reali di Servo/WebRender.
- Aggiornamenti incrementali e invalidazione a granularità fine.
- Accessibilità nativa e integrazione con l'infrastruttura di accessibilità già presente.
- Bridge JavaScript esplicito, tipizzato e con capability controllate.
- Compatibilità non regressiva con HTML, CSS e JavaScript tradizionali.

### 1.1 Invarianti non negoziabili

- Nessuna modifica globale alla semantica HTML/CSS per introdurre le regole UIAI.
- Nessuna API Servo, WebRender, Stylo, Taffy o SpiderMonkey può essere presunta: prima di usarla va verificata nel branch e nella versione effettiva.
- Nessun cast diretto di dati binari non validati a strutture Rust.
- Nessun `unsafe` nel core UIAI sicuro.
- Nessun mock, stub o risultato simulato nel codice produttivo.
- Ogni feature completata deve avere test reali e diagnostica osservabile.
- Le prestazioni dichiarate devono essere misurate e riferite al sottoinsieme e alle condizioni effettivamente garantite.

## 2. Baseline Servo verificata

I seguenti valori sono stati controllati nei manifest del branch indicato in intestazione. Sono una fotografia del branch a quel commit, non una promessa che versioni future restino uguali.

| Elemento | Valore verificato |
|---|---|
| Repository | `kimiko88/servo` |
| Branch di baseline | `main` |
| Commit | `3addaad3820d068c5f9512a964785ae9427916b4` |
| Servo package version | `0.9.0` |
| Rust edition | `2024` |
| Cargo workspace resolver | `2` |
| Layout | Stylo e Taffy sono presenti nell'architettura/dipendenze del branch |
| Taffy | `0.16.1` |
| JavaScript engine crate | `mozjs 0.28.0` |
| WebRender | `0.70.1` |
| WebRender API | `0.70.0` |
| UI shell | `ports/servoshell` |

La versione `mozjs 0.28.0` è il dato verificato nel manifest/lockfile. Non deve essere chiamata “ESR 153” o associata a una ESR specifica senza una fonte/versione upstream che dimostri tale corrispondenza.

Componenti già presenti e verificati nel layout del repository:

- `components/config`
- `components/constellation`
- `components/script`
- `components/layout`
- `components/paint`
- `components/fonts`
- `components/net`
- `ports/servoshell`

Il workspace principale dichiara attualmente i propri membri espliciti in `Cargo.toml`; l'aggiunta di un nuovo crate UIAI richiede quindi una modifica consapevole ai membri del workspace e alle dipendenze necessarie. Non presumere che un nuovo crate venga incluso automaticamente.

## 3. Separazione dei crate e sicurezza Rust

### 3.1 Core sicuro

Il crate che ospita il motore UIAI (nome proposto: `uiai_engine`) MUST dichiarare:

```rust
#![forbid(unsafe_code)]
```

La regola vale anche per i moduli che costituiscono il core:

- lexer e parser;
- AST e identità dei nodi;
- type checker e validatore semantico;
- layout UIAI;
- encoder/decoder SGBIN;
- writer e serializer;
- invalidazione e aggiornamento incrementale;
- proiezione accessibile;
- interfacce sicure verso il bridge.

La stessa regola SHOULD essere applicata ai crate UIAI ausiliari quando non contengono FFI indispensabile.

### 3.2 FFI isolato

L'eventuale integrazione con SpiderMonkey o altre API native deve essere isolata in un confine FFI dedicato. L'uso di `unsafe`:

1. MUST essere confinato a un crate/modulo FFI piccolo e identificabile;
2. MUST avere commenti di safety per ogni blocco unsafe e invarianti di ownership/lifetime;
3. MUST esporre al core UIAI soltanto API sicure e ownership esplicite;
4. MUST essere verificato rispetto alle API presenti nella versione `mozjs` effettivamente bloccata dal repository;
5. MUST NOT propagarsi come requisito di `unsafe` al parser, type checker, layout o SGBIN.

### 3.3 Buffer e memory mapping

L'uso di `memmap2` o di buffer condivisi non autorizza reinterpretazioni arbitrarie della memoria. I buffer SGBIN devono essere validati prima di essere esposti alle viste sicure. Le API pubbliche devono impedire accessi fuori intervallo, aliasing mutabile non controllato e uso dopo la scadenza del backing storage.

### 3.4 Codice di produzione e test

- Nel codice produttivo sono vietati `todo!()`, `unimplemented!()`, placeholder, stub e risposte simulate.
- Nei test sono ammessi fixture, fake controllati e mock di dipendenze esterne, purché non siano spacciati per implementazione o test end-to-end.
- Un test che non esercita il comportamento reale deve essere etichettato come unit test/fake e non può soddisfare da solo un requisito d'integrazione.

## 4. Sintassi UIAI e type system

UIAI non usa il cascade CSS. Le proprietà sono valori tipizzati appartenenti a un componente o nodo dichiarato; non esistono ereditarietà o precedenze implicite tra nodi.

### 4.1 Grammatica EBNF

La grammatica seguente definisce il nucleo sintattico UIAI. Nuove produzioni richiedono una modifica versionata di questa specifica e test del parser.

```ebnf
document          = "uiai", version, "{", { declaration }, "}" ;
version           = integer, ".", integer ;

declaration       = token_decl
                  | trait_decl
                  | component_decl
                  | state_decl
                  | action_decl
                  | animation_decl ;

token_decl        = "token", identifier, ":", type_name, "=", value, ";" ;
trait_decl        = "trait", identifier, "{", { trait_member }, "}" ;
trait_member      = property_decl ;

component_decl    = "component", identifier, [ ":", identifier ],
                    "{", { component_member }, "}" ;

component_member  = trait_use
                  | property_decl
                  | child_decl
                  | override_block
                  | state_decl
                  | animation_decl
                  | event_binding ;

trait_use         = "use", identifier, ";" ;
property_decl     = identifier, ":", value, ";" ;

child_decl        = identifier, ":", identifier,
                    [ "{", { component_member }, "}" ], [ ";" ] ;

override_block    = "@", override_key, "{",
                    { override_member }, "}" ;
override_member   = property_decl | override_block ;

override_key      = "sm" | "md" | "lg" | "xl"
                  | "light" | "dark"
                  | "hover" | "focus" | "focus-visible"
                  | "active" | "disabled" ;

state_decl        = "state", identifier, ":", type_name,
                    [ "=", value ], ";" ;

action_decl       = "action", identifier, "(",
                    [ parameter_list ], ")", [ ":", type_name ], ";" ;
parameter_list    = parameter, { ",", parameter } ;
parameter         = identifier, ":", type_name ;

event_binding     = "on", event_name, "do", identifier, ";" ;

animation_decl    = "anim", identifier, "{", { animation_track }, "}" ;
animation_track   = identifier, "from", value, "to", value,
                    "duration", duration, [ "ease", identifier ], ";" ;

value             = literal
                  | token_reference
                  | list_value ;

literal           = number, [ unit ]
                  | string
                  | color
                  | boolean
                  | "null" ;

token_reference   = "$", identifier ;
list_value        = "[", [ value, { ",", value } ], "]" ;

type_name         = "Bool" | "Int" | "Number" | "Length"
                  | "Percent" | "Color" | "Text" | "Duration"
                  | "Angle" | identifier ;

unit              = "u" | "px" | "%" | "fr"
                  | "ms" | "s" | "deg" | "turn" ;
duration          = number, ( "ms" | "s" ) ;
boolean           = "true" | "false" ;
color             = "#", hex_digit, hex_digit, hex_digit,
                    hex_digit, hex_digit, hex_digit,
                    [ hex_digit, hex_digit ] ;

number            = [ "-" | "+" ], digit, { digit },
                    [ ".", digit, { digit } ],
                    [ ( "e" | "E" ), [ "-" | "+" ], digit, { digit } ] ;
integer           = digit, { digit } ;

identifier        = identifier_start, { identifier_continue } ;
identifier_start  = letter | "_" ;
identifier_continue = identifier_start | digit | "-" ;
string            = '"', { string_char | escape }, '"' ;
escape            = backslash, ( quote | backslash | "n" | "r" | "t" | "u", hex4 ) ;
backslash         = ? U+005C REVERSE SOLIDUS ? ;
quote             = ? U+0022 QUOTATION MARK ? ;
string_char       = ? qualsiasi scalar value Unicode tranne virgolette, backslash e control character non escaped ? ;
event_name        = identifier ;

letter            = "A"…"Z" | "a"…"z" ;
digit             = "0"…"9" ;
hex_digit         = digit | "A"…"F" | "a"…"f" ;
hex4              = hex_digit, hex_digit, hex_digit, hex_digit ;
```

### 4.2 Tokenizzazione e parser

- L'input MUST essere UTF-8 valido.
- Gli identificatori sono ASCII nel nucleo v1; il testo delle stringhe è UTF-8.
- Gli spazi Unicode di separazione riconosciuti dal lexer devono essere definiti una sola volta e testati.
- Sono supportati commenti di riga `// ...` e commenti di blocco `/* ... */`; i commenti di blocco non sono annidabili.
- Gli escape delle stringhe seguono la produzione `escape`; sequenze non valide e surrogate UTF-16 isolate sono rifiutate.
- Il parser deve essere LL(1) o dimostrare formalmente un lookahead limitato equivalente; niente backtracking non delimitato.
- Gli errori devono riportare codice stabile, offset byte, riga/colonna e contesto sintattico.
- Il lexer deve distinguere token numerici, identificatori, stringhe, colori e delimitatori senza dipendere da API non verificate.

### 4.3 Tipi, unità e proprietà

Ogni proprietà UIAI deve essere registrata in uno schema tipizzato che dichiari almeno:

- tipo e dominio ammesso;
- valore iniziale/default;
- unità accettate e conversioni;
- vincoli di range;
- se la proprietà è animabile;
- categoria di invalidazione generata dalla modifica;
- ruolo nella semantica accessibile, se applicabile.

Regole:

1. Una proprietà sconosciuta è un errore di type checking; non deve essere ignorata silenziosamente.
2. Un token inesistente o con tipo incompatibile è un errore statico.
3. `u` è l'unità logica UIAI. `px` è un alias esatto di `u`, non un riferimento al cascade CSS. Il device scale si applica al confine di output/rendering.
4. `%` è valido soltanto per proprietà il cui schema dichiara una base percentuale non ambigua.
5. `fr` è ammesso soltanto nei descrittori di traccia Grid che lo supportano.
6. `ms` e `s` sono unità di durata; `deg` e `turn` sono unità angolari.
7. Non esiste ereditarietà automatica. Un valore condiviso deve essere richiamato esplicitamente tramite token o trait.
8. Le conversioni devono essere deterministiche e non dipendere da locale, timezone o rounding della piattaforma.

### 4.4 Trait, merge e precedenza

- I trait sono insiemi nominati di proprietà tipizzate, non regole globali.
- I trait vengono applicati nell'ordine dichiarato, ma due trait che assegnano la stessa proprietà generano un conflitto statico, salvo che la composizione espliciti una regola di risoluzione.
- Le proprietà locali del componente prevalgono sui valori provenienti dai trait.
- Le dichiarazioni duplicate nella stessa classe di precedenza sono un errore; l'ordine accidentale del parser non può determinare il risultato.
- Le regole di override vengono risolte in un ordine fisso: base/trait, proprietà locali, breakpoint responsive, schema light/dark, stato interattivo.
- Breakpoint predefiniti v1: `sm >= 640u`, `md >= 768u`, `lg >= 1024u`, `xl >= 1280u`. Per più breakpoint corrispondenti vince quello con soglia maggiore. Le soglie sono logical units e non vengono lette dal CSS.
- `light` e `dark` sono condizioni mutuamente esclusive.
- Precedenza degli stati, dal meno al più forte: `hover`, `focus`, `focus-visible`, `active`, `disabled`. Lo stato disabled prevale sempre sugli stati di interazione positiva.
- Gli override annidati rappresentano condizioni congiunte, per esempio breakpoint + schema colore + stato.
- Per lo stesso nodo, proprietà e tupla di condizioni, più assegnazioni sono rifiutate a compile-time. Nessun tie-break dipende dall'ordine casuale di hash map o parsing.

### 4.5 State, animazioni, form e azioni

- Le dichiarazioni `state` sono valori runtime tipizzati, con ownership e lifecycle espliciti. La mutazione deve passare dal runtime UIAI e invalidare le dipendenze registrate.
- Le dichiarazioni `anim` devono essere type checked: proprietà animabile, tipi compatibili, durata finita e funzione easing registrata.
- Un'animazione non può introdurre scritture arbitrarie al scene graph o aggirare le regole di invalidazione.
- Gli eventi `on ... do ...` possono riferirsi soltanto ad azioni dichiarate e autorizzate nel registry/capability set del documento.
- Le azioni non devono ottenere accesso implicito a rete, filesystem, privilegi dell'embedder o API native.
- I componenti form devono dichiarare schema dei campi, required/optional, validatori, messaggi diagnostici e comportamento del focus in caso di errore.
- Le validazioni sincrone devono essere deterministiche; le validazioni asincrone devono avere lifecycle, cancellazione e gestione degli esiti obsoleti espliciti.

## 5. Scene graph e modello dei nodi

Il modello UIAI è un grafo ad albero ordinato per il layout e la semantica visiva. Riferimenti a segnali e risorse possono essere condivisi, ma non devono creare cicli strutturali tra nodi.

Ogni nodo logico deve avere:

- identità stabile nell'AST/runtime;
- kind tipizzato e schema delle proprietà;
- relazioni ordinate con i figli;
- dipendenze verso token, state, animazioni e risorse;
- semantica accessibile indipendente dalla sola geometria visiva.

L'identità runtime stabile non deve dipendere esclusivamente dall'indice fisico in SGBIN, perché l'inserimento di un nodo può spostare gli indici. La corrispondenza tra identità logiche e indici binari va ricostruita e validata per ogni snapshot.

## 6. Layout deterministico e complessità

Servo utilizza già Stylo e Taffy. UIAI deve implementare un modello di layout separato e circoscritto, riutilizzando le librerie soltanto attraverso API effettivamente verificate e senza cambiare la semantica del layout Web.

### 6.1 Due passate e misurazione

Il fast path UIAI usa:

1. **Constraints Down:** distribuisce vincoli espliciti dal contenitore ai discendenti.
2. **Content Measurement:** misura testo, font, immagini e contenuto intrinseco tramite interfacce deterministiche e cache validate.
3. **Sizes Up:** aggrega le misure e risolve le dimensioni secondo le regole del sottoinsieme UIAI.

La misurazione del contenuto non va nascosta nel costo delle due passate. Il benchmark deve contabilizzare anche il numero di caratteri/code point, run di font, risorse e richieste di measurement.

### 6.2 Garanzia O(N)

O(N) è una garanzia per il sottoinsieme UIAI fast-path, non per ogni possibile combinazione di Grid, Flexbox, contenuto intrinseco o testo.

La garanzia vale soltanto quando:

- il numero di nodi e archi è proporzionale a N;
- ogni nodo ha un numero limitato e documentato di vincoli/proprietà;
- il grafo delle dipendenze è aciclico o i cicli sono rilevati prima della risoluzione;
- il numero di misurazioni per nodo è limitato e la misura è memoizzata per input equivalenti;
- le regole di Grid/Flex supportate non richiedono iterazioni globali non limitate;
- le dimensioni percentuali hanno una base risolta e non introducono cicli;
- il testo è misurato con costo separato O(C) rispetto ai caratteri/run effettivi.

Il costo dichiarato è quindi O(N + C + R), dove C è il volume di contenuto testuale misurato e R è il numero di risorse/measurement esterne. Per documenti con C e R limitati per nodo si può riportare la forma O(N).

### 6.3 Deopt deterministica

Devono attivare il percorso UIAI generale, o una diagnostica esplicita se non disponibile:

- dimensioni intrinseche non risolvibili nel sottoinsieme;
- cicli di dipendenze tra dimensioni;
- percentuali con base indefinita;
- Grid/Flex con algoritmo o vincolo non coperto dalla prova O(N);
- measurement di testo/font che richieda un percorso non deterministico o non cacheabile;
- contenuti dinamici che invalidino le precondizioni del fast path.

La deopt deve mantenere la semantica UIAI e produrre un motivo diagnostico stabile. Non deve attivare automaticamente Stylo/CSS.

### 6.4 Invalidazione

Le categorie di invalidazione sono un bitset: possono essere combinate quando un cambiamento ha più effetti.

| DirtyFlag | Significato | Effetto atteso |
|---|---|---|
| `Layout` | Geometria o vincoli cambiati | Ricalcolo dimensioni/posizioni e aggiornamento dei risultati dipendenti. |
| `Paint` | Contenuto visivo o parametri di disegno cambiati | Aggiornamento delle risorse/delle primitive grafiche interessate, senza relayout se la geometria resta invariata. |
| `HitTest` | Aree interattive, clip effettive o trasformazioni per input cambiate | Aggiornamento della mappa hit-test e delle coordinate di input. |
| `CompositorOnly` | Proprietà risolvibili dal compositor | Aggiornamento del compositing senza ricalcolo del layout. |

Regole ulteriori:

- `Layout` implica almeno `Paint` e `HitTest` per i nodi la cui geometria cambia.
- `transform`, `clip`, `layer` ed `effect` non devono invalidare il layout quando restano compositor-only.
- Una trasformazione che cambia l'inversa delle coordinate o la regione cliccabile deve invalidare anche `HitTest`.
- Clip, stacking, visibilità e ordine di compositing devono essere aggiornati nel dominio corretto; non sono automaticamente trasparenti a input e rendering.
- Se un effetto non è supportato dal compositor e cambia i pixel, deve invalidare `Paint`.
- Nessun aggiornamento solo compositivo può causare un relayout completo.

## 7. SGBIN — formato binario

### 7.1 Versione e regole generali

Questa revisione definisce **SGBIN v1.1** per eliminare ambiguità sui conteggi e sulle sezioni.

- Magic: ASCII `SGBN`.
- Major: `1`.
- Minor: `1`.
- Endianness: little-endian.
- Header: esattamente 64 byte.
- Allineamento delle sezioni: 8 byte.
- Dimensioni fisse: NodeArena record 32 byte; SignalTable record 32 byte; PropTable record 16 byte.
- Gli offset sono relativi all'inizio del file, tranne gli offset stringa che sono relativi all'inizio della StringTable.
- `total_bytes` è la dimensione esatta del file SGBIN e MUST essere minore o uguale a `u32::MAX`, perché tutti gli offset/length di sezione v1.1 sono a 32 bit.
- Un reader che non supporta la versione dichiarata deve rifiutare il blob con errore di versione, non tentare una decodifica permissiva.
- Ogni writer deve emettere un layout canonico, con padding nullo e ordine delle sezioni prescritto.

### 7.2 Header SGBIN v1.1 — 64 byte

| Offset | Campo | Tipo | Dimensione | Regola |
|---:|---|---|---:|---|
| 0x00 | `magic` | byte[4] | 4 | `SGBN` |
| 0x04 | `major` | u16 | 2 | 1 |
| 0x06 | `minor` | u16 | 2 | 1 |
| 0x08 | `header_bytes` | u16 | 2 | 64 |
| 0x0A | `byte_order` | u8 | 1 | 1 = little-endian |
| 0x0B | `offset_width` | u8 | 1 | 4 = offset u32 |
| 0x0C | `flags` | u32 | 4 | 0 in v1.1 |
| 0x10 | `total_bytes` | u64 | 8 | Dimensione totale del blob |
| 0x18 | `signal_table_offset` | u32 | 4 | Offset assoluto SignalTable |
| 0x1C | `signal_count` | u32 | 4 | Numero record SignalTable |
| 0x20 | `prop_table_offset` | u32 | 4 | Offset assoluto PropTable |
| 0x24 | `prop_count` | u32 | 4 | Numero record PropTable |
| 0x28 | `string_table_offset` | u32 | 4 | Offset assoluto StringTable |
| 0x2C | `string_table_bytes` | u32 | 4 | Dimensione della StringTable inclusi i padding interni/finali |
| 0x30 | `node_arena_offset` | u32 | 4 | Offset assoluto NodeArena |
| 0x34 | `node_count` | u32 | 4 | Numero record NodeArena |
| 0x38 | `root_node_offset` | u32 | 4 | Deve coincidere con `node_arena_offset` |
| 0x3C | `reserved` | u32 | 4 | Deve essere zero |

I conteggi sono tutti espliciti: `signal_count`, `prop_count` e `node_count`. Non possono essere dedotti scandendo fino al primo record apparentemente nullo.

### 7.3 Ordine e posizione delle sezioni

L'ordine canonico è:

1. Header;
2. SignalTable;
3. PropTable;
4. StringTable;
5. NodeArena.

Ogni offset di sezione è allineato a 8 byte. Il writer calcola l'inizio di una sezione come `align_up(end_of_previous_section, 8)`. In forma esplicita:

- `signal_table_offset = 64`;
- `prop_table_offset = align_up(signal_table_offset + signal_count * 32, 8)`;
- `string_table_offset = align_up(prop_table_offset + prop_count * 16, 8)`;
- `node_arena_offset = align_up(string_table_offset + string_table_bytes, 8)`;
- `total_bytes = node_arena_offset + node_count * 32`.

Gli eventuali byte di padding tra sezioni sono tutti zero e fanno parte di `total_bytes`. Ogni formula deve usare aritmetica checked prima di essere valutata.

- `signal_table_offset` MUST essere 64.
- `prop_table_offset` MUST essere l'offset allineato successivo alla fine di SignalTable.
- `string_table_offset` MUST essere l'offset allineato successivo alla fine di PropTable.
- `node_arena_offset` MUST essere l'offset allineato successivo alla fine di StringTable.
- `root_node_offset` MUST essere uguale a `node_arena_offset`; il nodo radice è quindi il record 0.
- `total_bytes` MUST essere esattamente `node_arena_offset + node_count * 32`; non sono ammessi dati trailing non descritti.
- `node_count` MUST essere almeno 1.
- Le moltiplicazioni e somme per dimensioni/offset devono usare aritmetica checked prima di convertire a u32 o indicizzare buffer.

### 7.4 NodeArena — record di 32 byte

I nodi sono serializzati in ordine depth-first pre-order. Ogni riferimento a un nodo usa il suo indice zero-based nell'arena; `0xFFFFFFFF` rappresenta l'assenza di riferimento.

| Offset record | Campo | Tipo | Dimensione |
|---:|---|---|---:|
| 0x00 | `node_kind` | u16 | 2 |
| 0x02 | `flags` | u16 | 2 |
| 0x04 | `stable_node_id` | u32 | 4 |
| 0x08 | `first_child_index` | u32 | 4 |
| 0x0C | `next_sibling_index` | u32 | 4 |
| 0x10 | `subtree_bytes` | u32 | 4 |
| 0x14 | `prop_start` | u32 | 4 |
| 0x18 | `prop_count` | u16 | 2 |
| 0x1A | `reserved` | byte[6] | 6 |

La somma dei campi definiti è 26 byte; i restanti 6 byte sono esplicitamente riservati e MUST essere zero.

Semantica:

- `stable_node_id` è un identificatore non nullo e univoco all'interno del documento. È distinto dall'indice fisico nell'arena.
- `first_child_index` punta al primo figlio oppure vale il sentinel.
- `next_sibling_index` punta al fratello successivo oppure vale il sentinel.
- Il parent non è serializzato: è ricostruito dal traversal e validato rispetto alla struttura pre-order.
- `subtree_bytes` include il nodo corrente e tutti i suoi discendenti; è almeno 32, multiplo di 32 e non può superare la fine dell'arena.
- Per la radice `subtree_bytes = node_count * 32`.
- `prop_start` e `prop_count` identificano un intervallo contiguo di PropTable.
- `node_kind` deve essere un valore registrato per la versione del linguaggio; kind sconosciuti sono rifiutati.
- `flags` MUST essere zero in v1.1; bit diversi da zero sono rifiutati.

### 7.5 SignalTable — record di 32 byte

La disposizione conserva il campo `current_val` all'offset record `+0x14`.

| Offset record | Campo | Tipo | Dimensione |
|---:|---|---|---:|
| 0x00 | `sig_kind` | u16 | 2 |
| 0x02 | `ease_fn` | u16 | 2 |
| 0x04 | `source_sig` | u32 | 4 |
| 0x08 | `param_a` | f32 | 4 |
| 0x0C | `param_b` | f32 | 4 |
| 0x10 | `param_c` | f32 | 4 |
| 0x14 | `current_val` | f32 | 4 |
| 0x18 | `reserved` | byte[8] | 8 |

Enumerazioni e semantica v1.1:

- `sig_kind`: 0 = constant, 1 = tween. I valori 2..65535 sono riservati e rifiutati in v1.1.
- `ease_fn`: 0 = linear, 1 = ease-in, 2 = ease-out, 3 = ease-in-out, 4 = step-start, 5 = step-end. I valori 6..65535 sono riservati e rifiutati.
- `source_sig` è un indice SignalTable valido oppure `0xFFFFFFFF` se non esiste una sorgente.
- Per `constant`: `current_val` contiene il valore costante; `param_a`, `param_b` e `param_c` devono essere 0; `source_sig` deve essere il sentinel e `ease_fn` deve essere 0.
- Per `tween`: `param_a` è lo start value, `param_b` l'end value e `param_c` la durata in secondi, strettamente positiva. Se `source_sig` è diverso dal sentinel, lo start value effettivo è `source_sig.current_val + param_a`; il grafo dei segnali deve essere aciclico. `current_val` è il sample iniziale.
- Il tempo normalizzato è `t = clamp(elapsed_seconds / param_c, 0, 1)`. Le curve sono: linear = `t`; ease-in = `t²`; ease-out = `1-(1-t)²`; ease-in-out = `3t²-2t³`; step-start = 1; step-end = 0 per t<1 e 1 per t=1.
- Il valore tween è `start + (end - start) * curve(t)`; l'evaluator deve usare la stessa precisione e regole di clamp su tutte le piattaforme supportate.
- `current_val` è il valore iniziale serializzato del segnale. Lo stato runtime mutabile deve essere mantenuto in una struttura di runtime separata, non scrivendo in-place nel blob condiviso immutabile.
- Tutti i campi `f32` devono essere finiti. NaN e ±Infinity sono rifiutati.
- Gli 8 byte riservati MUST essere zero.

### 7.6 PropTable — record di 16 byte

| Offset record | Campo | Tipo | Dimensione |
|---:|---|---|---:|
| 0x00 | `key_string_rel` | u32 | 4 |
| 0x04 | `value_kind` | u16 | 2 |
| 0x06 | `flags` | u16 | 2 |
| 0x08 | `value_payload` | u64 | 8 |

- `key_string_rel` è relativo all'inizio della StringTable e deve puntare all'inizio di una string entry valida.
- `value_kind` v1.1: 0 = Bool, 1 = I64, 2 = F32, 3 = StringRef, 4 = NodeRef, 5 = Null, 6 = ColorRGBA8, 7 = LengthU, 8 = PercentF32, 9 = DurationMs, 10 = AngleRadF32, 11 = GridTrackFrF32, 12 = SignalRef.
- Bool ammette soltanto 0 o 1 nell'intero payload a 64 bit.
- I64 usa rappresentazione two's complement little-endian.
- F32 usa i 32 bit meno significativi; i 32 bit più significativi devono essere zero; NaN e Infinity sono rifiutati.
- StringRef usa i 32 bit meno significativi come offset relativo alla StringTable; i bit alti devono essere zero.
- NodeRef e SignalRef usano i 32 bit meno significativi come indice della rispettiva tabella; i bit alti devono essere zero.
- Null richiede payload zero.
- ColorRGBA8 usa i 32 bit meno significativi come byte RGBA nell'ordine R, G, B, A; i bit alti devono essere zero.
- LengthU è un F32 finito espresso in unità logiche UIAI; PercentF32 è un F32 finito normalizzato con 1.0 = 100%; AngleRadF32 è espresso in radianti; GridTrackFrF32 è un coefficiente fr non negativo. Per tutti, i bit alti del payload devono essere zero.
- DurationMs è un intero u32 di millisecondi nei 32 bit meno significativi; i bit alti devono essere zero.
- `flags` deve essere zero in v1.1.
- Ogni proprietà appartiene a un solo nodo; gli intervalli indicati dai nodi devono coprire PropTable senza overlap e senza record orfani.
- Un nodo non può dichiarare due volte la stessa chiave proprietà.

### 7.7 StringTable

La StringTable è una sequenza di entry:

```text
u32 byte_length
byte[byte_length] utf8_payload
zero padding fino al successivo multiplo di 4
```

- L'offset di una stringa è relativo all'inizio della StringTable e punta al campo `byte_length`.
- Le stringhe non hanno terminatore NUL.
- Il payload deve essere UTF-8 valido.
- Un offset deve identificare esattamente l'inizio di una entry, non un byte intermedio.
- Le lunghezze e i relativi padding devono rimanere entro `string_table_bytes`.
- Le entry vuote sono ammesse; gli offset fuori tabella o verso entry parziali sono rifiutati.
- Il writer può deduplicare stringhe identiche ma non è obbligato; l'output canonico MUST applicare una strategia unica e documentata, con ordine deterministico.

## 8. Validazione SGBIN e sicurezza del parser binario

Un blob SGBIN deve essere trattato come input non attendibile, anche se proviene da cache o storage locale.

La validazione deve avvenire prima di esporre qualunque vista o riferimento:

1. Verifica magic, major/minor, header_bytes, byte_order, offset_width e flags.
2. Verifica `total_bytes` rispetto alla lunghezza effettiva del buffer e ai limiti configurati.
3. Controllo checked di ogni somma, moltiplicazione, allineamento e conversione intera.
4. Verifica allineamento a 8 byte di tutte le sezioni.
5. Verifica ordine, dimensioni e assenza di sovrapposizioni delle sezioni.
6. Verifica padding zero e campi riservati zero.
7. Verifica dimensione record e conteggi espliciti.
8. Verifica indici, sentinel, riferimenti ai nodi, segnali, proprietà e stringhe.
9. Verifica UTF-8 e boundary esatti delle string entry.
10. Verifica finitezza dei floating point e domini dei valori.
11. Verifica grafo ad albero: niente cicli, nodi irraggiungibili, figli condivisi illegali o fratelli duplicati.
12. Verifica che il grafo dei segnali non contenga cicli.
13. Verifica `subtree_bytes`, traversal pre-order, root e profondità.
14. Verifica unicità di `stable_node_id` e delle chiavi di proprietà per nodo.

I limiti devono essere configurabili e avere default conservativi: dimensione massima blob, nodi, proprietà, segnali, string table, lunghezza di una singola stringa e profondità massima. Il superamento produce errore esplicito, non troncamento.

Il decoder MUST NOT usare `transmute`, cast di puntatori o dereferenziazione di strutture `repr(C)` per interpretare byte non validati. Deve decodificare gli scalari con letture little-endian sicure e viste controllate sui soli intervalli validati.

### 8.1 Definizione di zero-copy

Zero-copy significa che il decoder può mantenere riferimenti/slice al buffer originale validato senza duplicare integralmente NodeArena, SignalTable, PropTable o StringTable.

Non significa:

- reinterpretare byte arbitrari come strutture Rust;
- saltare la validazione;
- conservare riferimenti oltre il lifetime del backing buffer;
- consentire mutazioni condivise non sincronizzate;
- richiedere layout nativo o padding della piattaforma.

Le viste devono essere lifetime-bound al buffer e fornire accessor sicuri. Se un'API richiede una copia per ownership o mutabilità, la copia deve essere esplicita e contabilizzata.

## 9. Incremental Rendering

Questa sezione rende obbligatorio il rendering incrementale come parte dell'architettura UIAI, non come ottimizzazione facoltativa successiva.

### 9.1 Aggiornamenti dell'AST

- Le modifiche a un documento devono essere rappresentabili come patch localizzate dell'AST/scene graph.
- I nodi non modificati devono conservare identità logica e risultati cacheabili.
- Inserimenti/rimozioni devono aggiornare le relazioni e la mappa identità-indice senza invalidare indiscriminatamente l'intero documento.
- Una patch deve essere atomica: il runtime non deve esporre uno stato parzialmente applicato.
- Le patch obsolete o fuori ordine devono essere rilevate mediante revision/generation ID.

### 9.2 Cache e dipendenze

Le cache possono includere:

- risultati di type checking dipendenti da dichiarazioni/tipi;
- constraint e misura intrinseca;
- geometrie e risultati di layout;
- run di testo e misure dei font;
- risorse grafiche e handle WebRender;
- mappe hit-test;
- proiezioni accessibili.

Ogni cache deve dichiarare input, chiave/versione, dipendenze e condizioni di invalidazione. È vietato riutilizzare dati quando una dipendenza è stata invalidata o quando la versione del contesto non corrisponde.

### 9.3 Invalidazione mirata

- La modifica di una proprietà deve invalidare soltanto il nodo e i discendenti/dipendenti indicati dal dependency graph.
- Le modifiche esclusivamente compositive non devono produrre layout completo.
- Il cambio di testo invalida measurement e paint dei nodi dipendenti; la portata del relayout dipende dai vincoli del sottoalbero.
- La sostituzione di un'immagine con dimensioni intrinseche diverse invalida le geometrie che dipendono da tali dimensioni.
- La mutazione di state deve invalidare soltanto le proprietà/rami che dichiarano dipendenza da quello state.
- Le risorse grafiche invariate devono poter essere riutilizzate finché il loro owner e generation token restano validi.

### 9.4 Integrazione con il compositor

Gli aggiornamenti a transform/clip/layer/effect devono utilizzare il percorso compositor più appropriato realmente esposto dalla versione WebRender integrata. La specifica non impone nomi di metodi non verificati. L'implementazione deve identificare le primitive e le transazioni esistenti, documentare il mapping e misurare gli aggiornamenti senza relayout.

## 10. Accessibilità nativa

La scena UIAI deve avere una proiezione accessibile completa e coerente. L'accessibilità non può essere ricostruita soltanto dall'albero visuale né delegata a etichette inventate dal renderer.

### 10.1 Proiezione semantica

- Ogni controllo interattivo deve avere ruolo e nome accessibile, direttamente o tramite relazione semantica valida.
- Etichette, descrizioni, hint, stato checked/selected/expanded/disabled e relazioni tra controlli devono essere rappresentati esplicitamente.
- I nodi puramente decorativi devono essere esclusi dalla navigazione semantica o marcati come tali.
- Il focus visivo e quello accessibile devono restare sincronizzati.
- Gli identificatori accessibili devono poter essere correlati ai node ID UIAI stabili.
- La rimozione o sostituzione di un nodo deve aggiornare focus e relazioni senza lasciare riferimenti dangling.

### 10.2 Tastiera e focus

- Ogni azione interattiva deve essere raggiungibile da tastiera secondo il ruolo del controllo.
- Tab order, focus traversal e comportamento di Enter/Space/Arrow/Escape devono essere definiti per categoria di controllo.
- Il focus non può essere catturato senza un motivo semantico/documentato e un percorso di uscita.
- Le modifiche al focus devono generare gli eventi/proiezioni accessibili necessari.
- Gli stati `focus`, `focus-visible` e `disabled` devono riflettersi sia nella UI sia nell'albero accessibile.

### 10.3 Screen reader e integrazione Servo

- La proiezione deve integrarsi con il percorso accessibile già presente in Servo e con le API effettivamente adottate nel branch, incluso il confine AccessKit se confermato dal call graph.
- Non introdurre un secondo AXTree concorrente senza una motivazione architetturale dimostrata.
- Gli aggiornamenti devono essere incrementali e mantenere stabile l'identità accessibile dei nodi invariati.
- Testare nome, ruolo, valore, stato, relazioni, focus, live update e ordine di navigazione.
- Il comportamento deve essere verificato con test automatizzabili e, per i percorsi nativi, con almeno una verifica end-to-end su piattaforma supportata.

### 10.4 Form e messaggi

- Errori e messaggi di validazione devono essere associati al campo interessato.
- Un form invalidato deve rendere individuabile il primo errore senza spostamenti di focus inattesi.
- I controlli devono dichiarare required, stato di validità e descrizione dell'errore.
- Le azioni di submit/cancel devono essere disponibili con tastiera e assistive technology.

## 11. JavaScript Bridge e lifecycle

Il bridge collega il modello UIAI al runtime JavaScript senza esporre strutture interne o accesso privilegiato implicito.

- Tutte le API bridge devono essere verificate nel binding reale di SpiderMonkey/Servo; i nomi in questa specifica descrivono responsabilità, non firme API già esistenti.
- Le operazioni esposte devono essere tipizzate e validate.
- Le capability devono essere dichiarate e limitate per documento/contesto.
- Gli eventi devono essere serializzati o consegnati secondo un ordine definito.
- Event handler, state subscription, animation e resource load devono avere lifecycle e cancellazione espliciti.
- Il teardown del documento deve invalidare callback, timer, subscription e handle grafici ancora pendenti.
- Un errore nel bridge deve produrre diagnostica e non lasciare aggiornamenti parziali sul scene graph.
- Le API del bridge non devono bypassare CSP, origin isolation o le policy di sicurezza Web di Servo.

## 12. Integrazione con Servo, WebRender e configurazione

### 12.1 Collocazione architetturale

L'integrazione deve seguire le responsabilità già presenti nel repository:

- `components/config`: preferenze e configurazione, solo se la preferenza UIAI viene registrata nel sistema esistente.
- `components/script`: collegamento al lifecycle/script runtime, senza invadere il core UIAI sicuro.
- `components/layout`: confine di orchestrazione/layout, senza alterare la semantica Web.
- `components/paint`: confine di presentazione/paint e integrazione con WebRender.
- `components/fonts`: misurazione e disponibilità dei font attraverso le API effettive del componente.
- `components/constellation`: coordinamento tra contesti/documenti soltanto dove il call graph reale ne dimostri la responsabilità.
- `ports/servoshell`: abilitazione e presentazione nel client shell, senza introdurre dipendenze UIAI nel core Web non necessarie.

La collocazione precisa di ciascun adattatore deve essere decisa dopo aver tracciato il flusso reale dei dati e delle dipendenze. Non introdurre un nuovo proprietario della stessa policy/cache se ne esiste già uno.

### 12.2 Cargo workspace

- Il nuovo crate deve essere aggiunto esplicitamente ai membri del workspace principale o a un workspace separato deliberato.
- Le dipendenze devono seguire la convenzione di workspace già presente.
- Il core UIAI non deve dipendere da `servoshell`.
- Evitare dipendenze cicliche tra script, layout e paint.
- Ogni crate nuovo deve avere test unitari e documentazione del proprio confine.

### 12.3 Preferenza di attivazione

La chiave proposta è `uiai_engine_enabled`, coerente con la convenzione di Servo basata su nomi di preferenze come `dom_bluetooth_enabled`.

La preferenza deve essere registrata nel sistema di configurazione effettivo prima di essere usata. L'esempio d'invocazione atteso da verificare end-to-end è:

```sh
./mach run -- --pref uiai_engine_enabled=true
```

La posizione degli argomenti deve essere verificata contro il parser CLI reale della modalità `mach` usata; l'esempio non autorizza ad aggiungere un parser parallelo o un'opzione shell non supportata.

### 12.4 WebRender e font

- La baseline usa WebRender `0.70.1` e `webrender_api 0.70.0`.
- Prima di implementare animazioni, proprietà dinamiche, clip o transform, verificare tipi e API nel codice e nelle dipendenze bloccate.
- Non vincolare la specifica a un metodo come `Transaction::update_dynamic_properties` senza averlo verificato nella versione presente.
- Non assumere che `FontInstanceKey` sia creato o posseduto dal crate fonts: tracciare il confine fonts/WebRender e usare la responsabilità reale.
- Gli handle devono avere ownership/lifecycle definiti e non possono essere riutilizzati dopo invalidazione.

### 12.5 Policy e caricamento

- Deve esistere un unico proprietario per la policy di sicurezza UIAI per documento/origin; evitare cache duplicate o responsabilità sovrapposte tra constellation, net e script.
- Il proprietario deve essere identificato tramite il call graph e i tipi effettivi del branch.
- Nomi ipotetici come `SitePolicyCache` o `http_loader` non sono contratti: percorsi, moduli e API vanno verificati prima di essere citati nel codice.
- Caricamento e cache SGBIN devono rispettare origin, partitioning, CSP e lifecycle di Servo.
- Input di rete resta non attendibile e passa sempre attraverso il validatore SGBIN.

## 13. Testing e benchmarking

Una funzionalità UIAI non è completata senza test che dimostrino comportamento, errori, sicurezza e regressioni. I test devono essere eseguibili nel repository e non devono riportare esiti non osservati.

| Area | Test richiesti |
|---|---|
| Lexer/parser | Golden test, tokenizzazione, escape, commenti, errori sintattici, LL(1), fuzzing e corpus malformato. |
| Type checker | Tipi validi/invalidi, token mancanti, unità incompatibili, proprietà sconosciute, conflitti tra trait e override. |
| State/animation | Lifecycle, transizioni, valori fuori range, easing sconosciuti, cancellazione e race obsoleti. |
| SGBIN writer | Output deterministico, round-trip encode/decode, canonical padding, conteggi, offset e dimensioni. |
| SGBIN reader | Corruzione mirata, overflow, riferimenti fuori tabella, UTF-8 invalido, NaN/Infinity, profondità e limiti. |
| Layout | Geometrie deterministiche, percentuali, testo/font, intrinsic size, Grid/Flex nel sottoinsieme garantito e deopt. |
| Invalidazione | Matrice proprietà → DirtyFlag, no relayout compositor-only, HitTest aggiornato correttamente. |
| Incremental rendering | Patch AST, riuso cache, nodi invariati, aggiornamenti atomici e generation mismatch. |
| Compositor | Transform/clip/layer/effect, stacking, hit-test, risorse riutilizzate e assenza di relayout non necessario. |
| JS Bridge | Eventi, state, capability, lifecycle, teardown, errori e cancellazione. |
| Accessibilità | Proiezioni, ruolo/nome/valore/stato, focus, tastiera, relazioni e navigazione screen reader. |
| Fallback/deopt | Selezione esplicita, errori stabili, no fallback silenzioso e separazione dalla pipeline Web. |
| Integrazione Servo | Build dei crate toccati, test unitari, test d'integrazione e regressioni HTML/CSS esistenti. |
| Performance | Benchmark O(N) nel sottoinsieme garantito, curve N/C/R, memoria, cache hit e confronto incrementale/full. |

### 13.1 Benchmark

Ogni benchmark deve indicare:

- commit, target, toolchain e configurazione;
- distribuzione e numero di nodi N;
- volume di testo C e risorse/measurement R;
- forma dell'albero e distribuzione dei figli;
- percentuale di cache hit/miss;
- tempo di parse, validation, layout, paint e update separati;
- memoria allocata e bytes copiati;
- numero di nodi invalidati per ciascuna patch.

Per sostenere O(N), eseguire serie di input crescenti e mostrare il rapporto tra tempo e dimensione del sottoinsieme controllando C e R. I casi che attivano deopt devono essere misurati separatamente e non inclusi nella prova del fast path.

### 13.2 Gate di completamento

Una feature può essere dichiarata completa soltanto se:

1. codice reale compilabile e privo di placeholder produttivi;
2. test richiesti aggiunti e superati;
3. test di sicurezza e input malformato pertinenti superati;
4. nessuna regressione nota nella pipeline HTML/CSS;
5. benchmark coerenti con le garanzie dichiarate;
6. diagnostica, documentazione e limiti aggiornati.

## 14. Regole per agenti e prompt di implementazione

Ogni IA o agente che lavora su UIAI deve leggere integralmente questa specifica prima di progettare o modificare codice.

Obblighi:

1. Verificare branch, HEAD, manifest, dipendenze, percorsi e API presenti nel branch di lavoro.
2. Non inventare crate, tipi, metodi, flag, moduli o percorsi.
3. Non applicare le regole UIAI alla pipeline HTML/CSS.
4. Non implementare fast path con garanzie di complessità più forti di quelle dimostrate.
5. Non usare fallback silenziosi né deopt verso CSS per errori UIAI.
6. Trattare SGBIN e tutti i dati esterni come non attendibili.
7. Mantenere il core UIAI safe Rust e confinare FFI/unsafe.
8. Implementare codice produttivo reale, senza TODO/stub/mock simulati.
9. Aggiungere i test reali richiesti per la funzionalità modificata.
10. Aggiornare questa specifica quando cambia un contratto pubblico del linguaggio o del formato binario.

In caso di conflitto tra richiesta di implementazione e specifica, l'agente deve fermare la modifica incompatibile, descrivere il conflitto con riferimenti al codice del branch e proporre una soluzione coerente prima di alterare un contratto.

## 15. Mappa dei confini e fonti da verificare prima di ogni implementazione

| Area | Percorso esistente da ispezionare | Verifica obbligatoria |
|---|---|---|
| Preferenze | `components/config` | Registro preferenze, naming e propagazione al documento. |
| Constellation | `components/constellation` | Lifecycle, policy ownership, routing e coordinamento. |
| Script/JS | `components/script` | Bindings SpiderMonkey, lifecycle e dispatch eventi. |
| Layout | `components/layout` | Confine layout, Stylo/Taffy e input/output geometrici. |
| Paint | `components/paint` | WebRender transaction, risorse, scene building e compositor. |
| Fonts | `components/fonts` | Measurement, font keys, glyph runs e confine WebRender. |
| Network | `components/net` | Caricamento, cache, origin e policy dei documenti. |
| Shell | `ports/servoshell` | Pref, opzioni CLI, apertura documenti e presentazione. |
| Workspace | `Cargo.toml` | Membri espliciti, resolver e versioni effettive. |

Questa tabella è una mappa iniziale dei punti di ispezione, non una dichiarazione che tutte le API necessarie siano già disponibili.

## 16. Checklist per ogni modifica

- [ ] Branch e commit di partenza verificati.
- [ ] API e tipi verificati nel codice del branch.
- [ ] Nessuna regressione HTML/CSS introdotta.
- [ ] Modalità UIAI selezionata esplicitamente.
- [ ] Parser/type checker aggiornati se cambia la semantica.
- [ ] SGBIN validato prima dell'accesso.
- [ ] Invalidazione coerente con le proprietà cambiate.
- [ ] Deopt/fallback esplicito e diagnosticabile.
- [ ] Accessibilità e input aggiornati.
- [ ] Test reali aggiunti/eseguiti.
- [ ] Benchmark aggiornati se cambia una garanzia prestazionale.
- [ ] Documentazione/versionamento aggiornati.

---

**Fine della SPEC_UIAI_SERVO.** La specifica governa l'architettura UIAI; le firme API e i punti d'integrazione concreti restano subordinati alla verifica del codice e delle versioni effettivamente presenti nel branch di lavoro.
