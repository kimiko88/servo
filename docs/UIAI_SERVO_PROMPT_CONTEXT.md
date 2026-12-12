# CONTEXT — SPEC_UIAI_SERVO (OBBLIGATORIO)

Prima di progettare, implementare, testare o modificare qualsiasi componente relativo a UIAI, leggi integralmente:

\`docs/SPEC_UIAI_SERVO.md\`

La specifica è il riferimento architetturale vincolante per:

- separazione tra pipeline UIAI nativa e Web HTML/CSS tradizionale;
- sintassi UIAI, grammatica EBNF e type system;
- scene graph e formato binario SGBIN v1.1;
- layout deterministico, sottoinsieme O(N), measurement e deopt;
- invalidazione, incremental rendering e compositing;
- accessibilità nativa, focus, tastiera e screen reader;
- JS Bridge, state, animazioni e capability;
- integrazione con Servo, WebRender, Stylo, Taffy e SpiderMonkey;
- sicurezza Rust/FFI, validazione dei buffer e fallback;
- test, fuzzing, benchmark e gate di completamento.

## Vincoli inderogabili

1. Verifica sempre branch, commit, Cargo manifest, dipendenze, percorsi e API nel codice effettivo del branch di lavoro. Non inventare metodi, tipi, crate, flag o percorsi.
2. Non applicare le regole UIAI alla pipeline HTML/CSS. Servo deve mantenere la compatibilità Web tradizionale.
3. Non reinterpretare silenziosamente documenti UIAI malformati come HTML e non fare fallback verso CSS senza una dichiarazione esplicita.
4. Non dichiarare O(N) fuori dal sottoinsieme e dalle precondizioni dimostrate nella specifica.
5. Tratta SGBIN e ogni input esterno come non attendibili: valida offset, dimensioni, allineamento, UTF-8, riferimenti, overflow, float, versioni, flag e limiti prima di accedere ai dati.
6. Il core UIAI deve restare safe Rust. Ogni FFI/unsafe indispensabile va confinato e sottoposto ad audit.
7. Produci codice completo, compilabile e produttivo: niente \`todo!()\`, \`unimplemented!()\`, placeholder o stub simulati. I mock sono ammessi soltanto nei test e devono essere riconoscibili come tali.
8. Aggiungi test reali per ogni modifica, inclusi casi invalidi, limiti, regressioni e integrazione quando pertinenti.
9. Non dichiarare test/build/benchmark superati se non sono stati realmente eseguiti.
10. Se la richiesta confligge con la specifica o con l'API reale di Servo, documenta il conflitto e proponi una soluzione coerente prima di introdurre modifiche incompatibili.

## Consegna richiesta all'agente

Nel riepilogo finale indica:
- file modificati e motivazione;
- API reali verificate e riferimenti ai percorsi;
- test eseguiti con comando ed esito effettivo;
- test non eseguiti e motivo;
- limiti, deopt o fallback introdotti;
- eventuali aggiornamenti necessari alla SPEC.

Questo contesto è condiviso dai prompt di implementazione: fare riferimento alla stessa specifica, senza copiarne versioni divergenti nei singoli prompt.
