# QA Ledger — plugin pawn-scraper

Clean-room: ditulis dari `pawn/pawnscraper.inc` (13 native,
konstanta INVALID_*, PAWN_SCRAPER_VERSION 22) + README repo asli
(Sreyas-Sreelal/pawn-scraper, GPL-3.0; contoh pemakaian tiap
native). Source Rust plugin asli tidak dibaca.

Verifikasi: `cargo test -p plugin-scraper --offline` — 6 test
lulus (contoh README persis, subset selector, recovery parser,
HTTP lokal + redirect + header + chunked). Belum diuji lewat
host/Pawn asli dan belum fetch HTTPS publik live (jalur TLS
rustls/webpki-roots sama dengan samp-server, terkompilasi).

## Native (persis pawnscraper.inc, 13)

| Native | Signature | Status |
|---|---|---|
| ParseHtmlDocument(document[]) | `s` | handle ≥0; kosong → INVALID_HTML_DOC |
| ResponseParseHtml(Response:id) | `i` | parse body response |
| HttpGet(url[], Header:id=INVALID_HEADER) | `si` | sinkron seperti asli; gagal → INVALID_HTTP_RESPONSE |
| HttpGetThreaded(playerid, callback[], url[], Header:id) | `issi` | async; callback(playerid, Response:id) main thread |
| ParseSelector(string[]) | `s` | invalid → INVALID_SELECTOR |
| CreateHeader(...) | `v` | pasangan key/value variadic; kosong → INVALID_HEADER |
| GetNthElementName/Text(doc, sel, idx, string[], size) | `iiiSi` | 1/0, potong size-1 |
| GetNthElementAttrVal(doc, sel, idx, attr[], string[], size) | `iiisSi` | attr absen → 0 |
| DeleteHtml/Selector/Response/Header(id) | `i` | 1 bila ada, 0 bila tidak |

## Mesin

- Parser HTML sendiri: void element, raw-text script/style, entity
  (nama umum + numerik), recovery tag tak seimbang, `<p>` implisit
  tertutup elemen blok/saudara, atribut quote/tanpa-quote/boolean.
- CSS subset: grup koma, descendant/`>`/`+`/`~`, tag/`*`/`#id`/
  `.class`, `[attr]` + `=`/`*=`/`^=`/`$=`/`~=`/`|=`, `:first-child`
  `:last-child` `:nth-child(an+b)` `:nth-of-type` `:first-of-type`
  `:last-of-type` `:empty` `:root` `:not(compound)`. Di luar subset
  = INVALID_SELECTOR.
- HTTP/1.1: redirect ≤5 (relatif/absolut), chunked, header custom,
  timeout 10 dtk, body cap 8 MiB; HTTPS via rustls + webpki-roots.
  Tanpa gzip (Accept-Encoding: identity).

## Batas

- Charset non-UTF8 di-decode lossy; `<base href>` tidak diikuti.
- Selector `:has`, pseudo-element, namespace: tidak didukung.
