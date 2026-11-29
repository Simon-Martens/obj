# Musenalm through the JSON file loader

Release benchmark of all 150 prototype requests on 148,486 JSON files in seven collections. Benchmark revision `80d42ba964` on `integration/file-ingestion`. Each of three sequential processes rebuilt every catalog and index using the fixture schemas with whole-record FTS enabled. Apple M5, 10 logical CPUs, macOS 27.2.1 arm64, Rust 1.100.0. Filesystem caches were left warm after a preliminary pass. Discovery, ingestion and scanning used the loader defaults. The benchmark submitted one request at a time in manifest order.

Run from the repository root with `cargo run --release --locked --offline -p obj-loader-json --example bench_musenalm_json`. The example prints one JSON sample. The request manifest and jq reference counts were copied from prototype revision `1f0d7ab36c`. [Requests](../../../crates/loader-json/examples/bench_musenalm_json/queries.json) · [Recorded samples](musenalm-json-loader-150-samples.json)

## Elapsed times

| Phase (ms) | Run 1 | Run 2 | Run 3 | Median |
|---|---:|---:|---:|---:|
| Runtime, manifest and schema setup | 4.787 | 1.283 | 1.204 | 1.283 |
| File discovery | 490.562 | 455.161 | 458.226 | 458.226 |
| Ingestion and index construction after discovery | 1,467.709 | 1,441.754 | 1,435.677 | 1,441.754 |
| Build including discovery | 1,958.271 | 1,896.914 | 1,893.903 | 1,896.914 |
| 150-query pass | 32,843.403 | 23,787.170 | 23,634.544 | 23,787.170 |
| End to end | 34,806.478 | 25,685.383 | 25,529.668 | 25,685.383 |

End to end starts before runtime creation and finishes after validating query counts and page lengths. Compilation, printing the JSON report and teardown fall outside that interval. The query pass includes preparation, planning, lookup or scanning, callbacks and count checks.

## Collections

Median milliseconds across three builds. Worker columns sum the overlapping time spent decoding JSON and emitting records into the index builder. File I/O, scheduling, cleanup and finalization are included in build wall time.

| Collection | Files | Discovery | Ingest and index | Build wall | Decode worker sum | Insert worker sum |
|---|---:|---:|---:|---:|---:|---:|
| agents | 4,010 | 11.379 | 84.020 | 95.399 | 94.564 | 442.145 |
| contents | 133,948 | 415.617 | 1,243.498 | 1,663.680 | 561.288 | 2,327.153 |
| entries | 4,928 | 14.699 | 56.772 | 71.013 | 38.377 | 185.100 |
| items | 4,180 | 12.437 | 35.358 | 48.203 | 9.312 | 34.409 |
| pages | 8 | 0.070 | 0.342 | 0.412 | 0.020 | 0.123 |
| places | 210 | 0.644 | 1.938 | 2.582 | 0.272 | 0.706 |
| series | 1,202 | 3.474 | 11.922 | 15.508 | 3.300 | 14.280 |

## Queries

Across the 150 per-request medians, p50 was 19.548 ms and nearest-rank p95 was 1033.941 ms. The slowest was Q077 at 2,390.809 ms.

The workload used 129 native queries and two catalog lookups. The benchmark client completed filtering for 13 requests, compound sorting for four and payload retrieval for two. Native includes equivalent predicates expressed in the branch query language. Catalog lookups use loader-generated record IDs. Client filters, compound ordering and payload reads are included in the corresponding elapsed times. Where the request spans all collections, the harness applies the page limit across collections and counts matches in all seven.

All three runs returned the requested page length for every case. The prototype count matched in 148 cases. For Q020 and Q027 the prototype oracle searches strings, while JsonLoader also searches numeric spellings. The branch exposes locators and counts. Prototype match evidence is outside this measurement. An independent traversal of the source JSON confirmed 2 entries and 1,899 contents contained 1808 only in a numeric value. The comparison checks counts and page lengths only.

Times are medians in milliseconds. Prepare covers translating the request. First measures time from request start through delivery of the first result and is blank for empty pages. Elapsed covers the entire request. Scan sums elapsed time inside concurrent JsonLoader scan callbacks. The candidates column counts visits across predicate leaves and can include repeated visits to a record. Source reads before a scan callback contribute to elapsed time. The manifest specifies the complete predicates, ordering and pagination for each ID.

| ID | Collection | Selection | Route | Expected | Matches | Returned | Prepare | First | Scan worker sum | Candidates | Elapsed |
|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Q001 | * | `FTS "Almanach"` | native | 3269 | 3269 | 50 | 0.0007 | 5.0475 | 48.5074 | 4872 | 40.7541 |
| Q002 | * | `FTS "Taschenbuch"` | native | 5608 | 5608 | 50 | 0.0003 | 5.8184 | 60.5698 | 6735 | 54.9497 |
| Q003 | * | `FTS "Leipzig"` | native | 2866 | 2866 | 50 | 0.0003 | 2.5881 | 24.0240 | 2948 | 24.3105 |
| Q004 | * | `FTS "Wien"` | native | 2995 | 2995 | 50 | 0.0003 | 5.6615 | 55.2827 | 7773 | 62.7277 |
| Q005 | * | `FTS "Goethe"` | native | 516 | 516 | 50 | 0.0004 | 6.2160 | 31.9170 | 1262 | 12.8948 |
| Q006 | * | `FTS "ü"` | native | 65548 | 65548 | 50 | 0.0003 | 32.5470 | 733.0922 | 148486 | 1143.0802 |
| Q007 | * | `FTS "a"` | native | 147798 | 147798 | 50 | 0.0003 | 34.4160 | 717.5944 | 148486 | 1152.6449 |
| Q008 | * | `FTS "__objekte_missing_7c9f31__"` | native | 0 | 0 | 0 | 0.0004 |  | 0.0000 | 0 | 0.0474 |
| Q009 | places | `FTS "Leipzig"` | native | 1 | 1 | 1 | 0.0001 | 0.0437 | 0.0019 | 1 | 0.0444 |
| Q010 | places | `FTS "Wien"` | native | 1 | 1 | 1 | 0.0003 | 0.0406 | 0.0018 | 1 | 0.0413 |
| Q011 | agents | `FTS "Goethe"` | native | 62 | 62 | 50 | 0.0001 | 7.2457 | 28.6303 | 579 | 7.2478 |
| Q012 | agents | `FTS "Schiller"` | native | 31 | 31 | 31 | 0.0002 | 13.8792 | 52.7496 | 1338 | 13.8814 |
| Q013 | agents | `FTS "Müller"` | native | 57 | 57 | 50 | 0.0003 | 0.9828 | 2.3722 | 78 | 0.9847 |
| Q014 | agents | `FTS "Text"` | native | 1742 | 1742 | 50 | 0.0003 | 25.5228 | 88.6747 | 2896 | 25.5242 |
| Q015 | agents | `FTS "https://"` | native | 2684 | 2684 | 50 | 0.0003 | 24.0386 | 82.5614 | 2684 | 24.0403 |
| Q016 | series | `FTS "Almanach"` | native | 325 | 325 | 50 | 0.0003 | 3.4190 | 1.0963 | 409 | 3.4202 |
| Q017 | series | `FTS "Taschenbuch"` | native | 390 | 390 | 50 | 0.0002 | 3.4175 | 1.0209 | 394 | 3.4188 |
| Q018 | entries | `FTS "Vergnügen"` | native | 228 | 228 | 50 | 0.0002 | 2.2761 | 2.4232 | 233 | 2.2776 |
| Q019 | entries | `FTS "Almanach"` | native | 1316 | 1316 | 50 | 0.0002 | 13.1532 | 13.9553 | 1627 | 13.1545 |
| Q020 | entries | `FTS "1808"` | native | 163 | 165 | 50 | 0.0003 | 2.8022 | 2.5808 | 296 | 2.8035 |
| Q021 | entries | `FTS "WIEN"` | native | 230 | 230 | 50 | 0.0001 | 7.7479 | 7.3952 | 893 | 7.7495 |
| Q022 | entries | `FTS "unbezeichnet"` | native | 1493 | 1493 | 50 | 0.0001 | 12.1542 | 13.5823 | 1504 | 12.1557 |
| Q023 | contents | `FTS "Liebe"` | native | 5307 | 5307 | 50 | 0.0002 | 100.1783 | 56.7617 | 12554 | 100.1824 |
| Q024 | contents | `FTS "Frühling"` | native | 1927 | 1927 | 50 | 0.0004 | 16.9242 | 8.8047 | 2011 | 16.9278 |
| Q025 | contents | `FTS "Lied"` | native | 60319 | 60319 | 50 | 0.0004 | 520.4112 | 311.3162 | 67750 | 520.4137 |
| Q026 | contents | `FTS "Der"` | native | 18825 | 18825 | 50 | 0.0003 | 622.4420 | 383.1964 | 81159 | 622.4450 |
| Q027 | contents | `FTS "1808"` | native | 215 | 2114 | 50 | 0.0003 | 28.9582 | 15.9346 | 3059 | 28.9627 |
| Q028 | items | `FTS "Theodor Springmann Stiftung"` | native | 4177 | 4177 | 50 | 0.0004 | 33.3968 | 9.2424 | 4177 | 33.3988 |
| Q029 | pages | `FTS "Musenalm"` | native | 7 | 7 | 7 | 0.0003 | 0.1752 | 0.0193 | 7 | 0.1758 |
| Q030 | entries | `FTS "Taschenbuch"` | native | 1264 | 1264 | 50 | 0.0112 | 39.6491 | 40.1345 | 4928 | 39.6511 |
| Q031 | places | `fictional = false` | native | 203 | 203 | 50 | 0.0024 | 0.0177 | 0.0000 | 0 | 0.0188 |
| Q032 | places | `fictional = true` | native | 7 | 7 | 7 | 0.0005 | 0.0023 | 0.0000 | 0 | 0.0029 |
| Q033 | places | `edit_state = "Edited"` | native | 210 | 210 | 50 | 0.0006 | 0.0032 | 0.0000 | 0 | 0.0039 |
| Q034 | places | `@record.id = "d7kbujq7399g22j"` | catalog | 1 | 1 | 1 | 0.0000 | 0.0016 | 0.0000 | 0 | 0.0016 |
| Q035 | places | `musenalm_id > 100` | native | 124 | 124 | 50 | 0.0013 | 0.0179 | 0.0000 | 0 | 0.0187 |
| Q036 | places | `musenalm_id <= 100` | native | 86 | 86 | 50 | 0.0005 | 0.0070 | 0.0000 | 0 | 0.0080 |
| Q037 | agents | `corporate_body = true` | native | 753 | 753 | 50 | 0.0004 | 0.0108 | 0.0000 | 0 | 0.0124 |
| Q038 | agents | `corporate_body = false` | native | 3257 | 3257 | 50 | 0.0004 | 0.0075 | 0.0000 | 0 | 0.0084 |
| Q039 | agents | `fictional = true` | native | 0 | 0 | 0 | 0.0003 |  | 0.0000 | 0 | 0.0025 |
| Q040 | agents | `fictional = false` | native | 4010 | 4010 | 50 | 0.0003 | 0.0047 | 0.0000 | 0 | 0.0056 |
| Q041 | agents | `edit_state = "Review"` | native | 39 | 39 | 39 | 0.0003 | 0.0067 | 0.0000 | 0 | 0.0093 |
| Q042 | agents | `profession = "Text"` | native | 1520 | 1520 | 50 | 0.0003 | 0.0117 | 0.0000 | 0 | 0.0125 |
| Q043 | agents | `musenalm_id >= 1000` | native | 3022 | 3022 | 50 | 0.0005 | 0.4940 | 0.0000 | 0 | 0.4949 |
| Q044 | entries | `year = 1808` | native | 60 | 60 | 50 | 0.0005 | 0.0253 | 0.0000 | 0 | 0.0278 |
| Q045 | entries | `year < 1800` | native | 1107 | 1107 | 50 | 0.0005 | 0.1368 | 0.0000 | 0 | 0.1380 |
| Q046 | entries | `year >= 1800 && year < 1850` | native | 3308 | 3308 | 50 | 0.0010 | 0.4408 | 0.0000 | 0 | 0.4418 |
| Q047 | entries | `@record.id = "00fx8ln651na0e3"` | catalog | 1 | 1 | 1 | 0.0000 | 0.0024 | 0.0000 | 0 | 0.0024 |
| Q048 | entries | `edit_state = "Edited"` | native | 2377 | 2377 | 50 | 0.0004 | 0.0070 | 0.0000 | 0 | 0.0077 |
| Q049 | entries | `pseudonym = false` | native | 4702 | 4702 | 50 | 0.0003 | 0.0084 | 0.0000 | 0 | 0.0091 |
| Q050 | contents | `entry = "00fx8ln651na0e3"` | native | 81 | 81 | 50 | 0.0004 | 0.0830 | 0.0000 | 0 | 0.0887 |
| Q051 | contents | `year = 1808` | native | 1942 | 1942 | 50 | 0.0005 | 0.0712 | 0.0000 | 0 | 0.0749 |
| Q052 | contents | `year >= 1800 && year < 1850` | native | 86764 | 86764 | 50 | 0.0009 | 11.0141 | 0.0000 | 0 | 11.0165 |
| Q053 | contents | `numbering = 1` | native | 2387 | 2387 | 50 | 0.0028 | 0.0260 | 0.0000 | 0 | 0.0292 |
| Q054 | contents | `numbering > 1 && numbering < 2` | native | 66 | 66 | 50 | 0.0014 | 20.0813 | 0.0000 | 0 | 20.0884 |
| Q055 | contents | `numbering >= 10` | native | 112778 | 112778 | 50 | 0.0028 | 14.7331 | 0.0000 | 0 | 14.7351 |
| Q056 | contents | `pseudonym = true` | native | 11672 | 11672 | 50 | 0.0021 | 0.0325 | 0.0000 | 0 | 0.0347 |
| Q057 | items | `basis = true` | native | 4177 | 4177 | 50 | 0.0004 | 0.0135 | 0.0000 | 0 | 0.0143 |
| Q058 | items | `public = true` | native | 0 | 0 | 0 | 0.0003 |  | 0.0000 | 0 | 0.0018 |
| Q059 | items | `owner = "Theodor Springmann Stiftung"` | native | 4177 | 4177 | 50 | 0.0011 | 0.0052 | 0.0000 | 0 | 0.0060 |
| Q060 | series | `frequency = "jährlich"` | native | 1187 | 1187 | 50 | 0.0005 | 0.0150 | 0.0000 | 0 | 0.0158 |
| Q061 | places | `name = "Leipzig"` | native | 1 | 1 | 1 | 0.0003 | 1.7903 | 0.2282 | 210 | 1.7907 |
| Q062 | places | `name ~ "zig"` | native | 3 | 3 | 3 | 0.0008 | 1.6689 | 0.2406 | 210 | 1.6697 |
| Q063 | places | `name:lower ~ "LEIPZIG"` | client filter | 1 | 1 | 1 | 0.0001 | 2.4470 | 0.0000 | 0 | 2.4472 |
| Q064 | places | `name ~ "Leip%"` | client filter | 1 | 1 | 1 | 0.0008 | 1.6220 | 0.1970 | 210 | 1.6221 |
| Q065 | places | `name !~ "zig"` | native | 207 | 207 | 50 | 0.0008 | 1.6808 | 0.1787 | 210 | 1.6818 |
| Q066 | agents | `name ~ "Goethe"` | native | 1 | 1 | 1 | 0.0010 | 35.1144 | 83.5839 | 4010 | 35.1153 |
| Q067 | agents | `name:lower ~ "goethe"` | client filter | 1 | 1 | 1 | 0.0003 | 110.1774 | 0.0000 | 0 | 110.1780 |
| Q068 | agents | `name ~ "%Goethe%"` | native | 1 | 1 | 1 | 0.0025 | 31.6407 | 80.5500 | 4010 | 31.6416 |
| Q069 | agents | `pseudonyms ~ ""` | native | 4010 | 4010 | 50 | 0.0020 | 31.4735 | 84.0554 | 4010 | 31.4748 |
| Q070 | agents | `name:folded ~ "GOETHE"` | client filter | 1 | 1 | 1 | 0.0003 | 101.6436 | 0.0000 | 0 | 101.6440 |
| Q071 | entries | `preferred_title ~ "Almanach"` | native | 1003 | 1003 | 50 | 0.0022 | 36.0659 | 39.9465 | 4928 | 36.0680 |
| Q072 | entries | `preferred_title:lower ~ "TASCHENBUCH"` | client filter | 1287 | 1287 | 50 | 0.0002 | 84.7361 | 0.0000 | 0 | 84.7372 |
| Q073 | entries | `title_statement ~ "WIEN"` | native | 225 | 225 | 50 | 0.0021 | 36.3198 | 38.6767 | 4928 | 36.3238 |
| Q074 | entries | `annotation !~ "Beschädigung"` | native | 4927 | 4927 | 50 | 0.0018 | 35.8869 | 37.9726 | 4928 | 35.8887 |
| Q075 | entries | `place_statement ~ "Wien"` | native | 645 | 645 | 50 | 0.0018 | 36.1137 | 38.4136 | 4928 | 36.1155 |
| Q076 | contents | `preferred_title ~ "Liebe"` | native | 2206 | 2206 | 50 | 0.0015 | 1010.4160 | 601.3867 | 133948 | 1010.4200 |
| Q077 | contents | `preferred_title:lower ~ "FRÜHLING"` | client filter | 818 | 818 | 50 | 0.0002 | 2390.8068 | 0.0000 | 0 | 2390.8088 |
| Q078 | contents | `incipit_statement ~ "Der"` | native | 7632 | 7632 | 50 | 0.0023 | 978.2445 | 587.7083 | 133948 | 978.2479 |
| Q079 | series | `title ~ "Taschenbuch"` | native | 351 | 351 | 50 | 0.0022 | 9.3838 | 2.9736 | 1202 | 9.3850 |
| Q080 | pages | `data.description:exists = true` | native | 8 | 8 | 8 | 0.0020 | 0.1442 | 0.0135 | 8 | 0.1446 |
| Q081 | entries | `places ?= "d7kbujq7399g22j"` | native | 888 | 888 | 50 | 0.0008 | 38.2680 | 39.1267 | 4928 | 38.2701 |
| Q082 | entries | `places ?!= "d7kbujq7399g22j"` | native | 3306 | 3306 | 50 | 0.0018 | 36.5318 | 39.2870 | 4928 | 36.5333 |
| Q083 | entries | `!(places ?= "d7kbujq7399g22j")` | native | 4040 | 4040 | 50 | 0.0021 | 36.7282 | 38.3667 | 4928 | 36.7295 |
| Q084 | entries | `language ?= "ger"` | native | 4922 | 4922 | 50 | 0.0016 | 36.2915 | 37.7192 | 4928 | 36.2927 |
| Q085 | entries | `language:each = "ger"` | native | 4925 | 4925 | 50 | 0.0018 | 36.6593 | 37.7390 | 4928 | 36.6602 |
| Q086 | entries | `carrier_type ?= "Band"` | native | 4903 | 4903 | 50 | 0.0014 | 36.2095 | 37.9181 | 4928 | 36.2106 |
| Q087 | entries | `content_type ?= "Text"` | native | 4903 | 4903 | 50 | 0.0013 | 36.5897 | 39.4747 | 4928 | 36.5907 |
| Q088 | entries | `agents.agent ?= "lngx6eyfw5qrzas"` | native | 5 | 5 | 5 | 0.0019 | 36.6419 | 38.6255 | 4928 | 36.6427 |
| Q089 | entries | `agents.type ?= "Verlag"` | native | 3653 | 3653 | 50 | 0.0017 | 36.3223 | 39.4848 | 4928 | 36.3237 |
| Q090 | entries | `agents.uncertain ?= true` | native | 0 | 0 | 0 | 0.0025 |  | 38.7927 | 4928 | 35.9384 |
| Q091 | entries | `items.owner ?= "Theodor Springmann Stiftung"` | native | 3911 | 3911 | 50 | 0.0020 | 36.7874 | 39.2027 | 4928 | 36.7885 |
| Q092 | entries | `items.public ?= true` | native | 0 | 0 | 0 | 0.0017 |  | 37.4908 | 4928 | 36.5159 |
| Q093 | entries | `items.media ?= "Original"` | native | 3856 | 3856 | 50 | 0.0017 | 36.2109 | 36.5544 | 4928 | 36.2120 |
| Q094 | entries | `musenalm_deprecated.status ?= "Original vorhanden"` | native | 3864 | 3864 | 50 | 0.0019 | 36.5513 | 38.3909 | 4928 | 36.5524 |
| Q095 | contents | `contributors.agents ?= "lngx6eyfw5qrzas"` | native | 0 | 0 | 0 | 0.0018 |  | 580.4709 | 133948 | 995.4886 |
| Q096 | contents | `contributors.type ?= "Autor:in"` | native | 70390 | 70390 | 50 | 0.0021 | 1014.9240 | 590.3855 | 133948 | 1014.9265 |
| Q097 | contents | `contributors.conjecture ?= true` | native | 0 | 0 | 0 | 0.0024 |  | 616.6515 | 133948 | 1019.0643 |
| Q098 | contents | `contributors.uncertain ?= true` | native | 0 | 0 | 0 | 0.0026 |  | 607.8230 | 133948 | 1028.3293 |
| Q099 | contents | `musenalm_type ?~ "Lied"` | native | 59586 | 59586 | 50 | 0.0027 | 1033.9376 | 623.5568 | 133948 | 1033.9409 |
| Q100 | contents | `language ?= "ger"` | native | 0 | 0 | 0 | 0.0027 |  | 603.1375 | 133948 | 1040.1122 |
| Q101 | series | `entries ?= "00fx8ln651na0e3"` | native | 1 | 1 | 1 | 0.0029 | 9.6400 | 3.2396 | 1202 | 9.6408 |
| Q102 | series | `related_entries.entry ?= "00fx8ln651na0e3"` | native | 0 | 0 | 0 | 0.0026 |  | 2.9127 | 1202 | 9.2678 |
| Q103 | items | `media ?= "Original"` | native | 4108 | 4108 | 50 | 0.0025 | 52.2419 | 12.1852 | 4180 | 52.2438 |
| Q104 | agents | `data.gnd.gender.label ?= "Weiblich"` | native | 106 | 106 | 50 | 0.0035 | 59.3662 | 108.8632 | 4010 | 59.3692 |
| Q105 | agents | `data.gnd.type ?~ "Person"` | native | 2684 | 2684 | 50 | 0.0028 | 35.3527 | 86.9382 | 4010 | 35.3547 |
| Q106 | agents | `data:null = true` | native | 1326 | 1326 | 50 | 0.0024 | 34.1956 | 86.4363 | 4010 | 34.1980 |
| Q107 | agents | `data:exists = true && data:null = false` | native | 2684 | 2684 | 50 | 0.0025 | 33.2544 | 83.6213 | 4010 | 33.2563 |
| Q108 | agents | `data.gnd.preferredName:exists = true` | native | 2684 | 2684 | 50 | 0.0045 | 44.2426 | 89.5304 | 5336 | 44.2449 |
| Q109 | agents | `@file.size >= 4096` | client filter | 2651 | 2651 | 50 | 0.0002 | 0.0587 | 0.0000 | 0 | 0.0591 |
| Q110 | entries | `edit_fielddata:null = true` | native | 4911 | 4911 | 50 | 0.0021 | 40.5905 | 45.1928 | 4928 | 40.5924 |
| Q111 | entries | `@record.byte_start = 0` | client filter | 4928 | 4928 | 50 | 0.0002 | 0.0645 | 0.0000 | 0 | 0.0649 |
| Q112 | entries | `musenalm_deprecated:null = true` | native | 25 | 25 | 25 | 0.0026 | 38.2260 | 43.1968 | 4928 | 38.2287 |
| Q113 | entries | `places:length = 0` | native | 951 | 951 | 50 | 0.0016 | 37.9381 | 40.9201 | 4928 | 37.9399 |
| Q114 | entries | `places:length > 0` | native | 3977 | 3977 | 50 | 0.0026 | 45.2484 | 45.1645 | 5879 | 45.2497 |
| Q115 | entries | `items:length >= 2` | native | 244 | 244 | 50 | 0.0025 | 74.1057 | 78.8209 | 9612 | 74.1083 |
| Q116 | contents | `contributors:length > 0` | native | 70428 | 70428 | 50 | 0.0032 | 1537.3686 | 895.6037 | 197468 | 1537.3713 |
| Q117 | contents | `contributors:length = 0` | native | 63520 | 63520 | 50 | 0.0019 | 1026.4258 | 587.5141 | 133948 | 1026.4283 |
| Q118 | contents | `contributors:length >= 3` | native | 254 | 254 | 50 | 0.0036 | 2052.3821 | 1208.1316 | 267642 | 2052.3868 |
| Q119 | contents | `@file.modified >= "2026-01-01T00:00:00Z"` | client filter | 133948 | 133948 | 50 | 0.0002 | 1.9185 | 0.0000 | 0 | 1.9194 |
| Q120 | contents | `incipit_statement = ""` | native | 42700 | 42700 | 50 | 0.0025 | 1026.4438 | 594.7301 | 133948 | 1026.4464 |
| Q121 | series | `entries:length >= 3` | native | 341 | 341 | 50 | 0.0035 | 16.9006 | 4.6545 | 2063 | 16.9018 |
| Q122 | series | `related_entries:length > 0` | native | 67 | 67 | 50 | 0.0023 | 17.6788 | 5.6589 | 2337 | 17.6803 |
| Q123 | items | `media:length > 0` | native | 4153 | 4153 | 50 | 0.0018 | 33.3467 | 10.3439 | 4207 | 33.3481 |
| Q124 | items | `@file.created:null = true` | client filter | 0 | 0 | 0 | 0.0002 |  | 0.0000 | 0 | 5.1175 |
| Q125 | pages | `@collection.name = "pages"` | client filter | 8 | 8 | 8 | 0.0000 | 0.0027 | 0.0000 | 0 | 0.0029 |
| Q126 | places | `fictional = false` | native | 203 | 203 | 50 | 0.0019 | 2.5109 | 0.0000 | 0 | 2.5137 |
| Q127 | places | `fictional = false` | client compound sort | 203 | 203 | 50 | 0.0012 | 2.3252 | 0.0000 | 0 | 2.3255 |
| Q128 | agents | `corporate_body = false` | native | 3257 | 3257 | 50 | 0.0009 | 29.5382 | 0.0000 | 0 | 29.5757 |
| Q129 | agents | `corporate_body = false` | native | 3257 | 3257 | 50 | 0.0020 | 27.0728 | 0.0000 | 0 | 27.1076 |
| Q130 | agents | `corporate_body = false` | native | 3257 | 3257 | 50 | 0.0023 | 27.7974 | 0.0000 | 0 | 27.8278 |
| Q131 | entries | `year >= 1800 && year < 1850` | client compound sort | 3308 | 3308 | 50 | 0.0033 | 77.7515 | 0.0000 | 0 | 77.7520 |
| Q132 | entries | `year >= 1800 && year < 1850` | client compound sort | 3308 | 3308 | 50 | 0.0037 | 58.2642 | 0.0000 | 0 | 58.2648 |
| Q133 | contents | `entry = "00fx8ln651na0e3"` | client compound sort | 81 | 81 | 50 | 0.0019 | 1.5509 | 0.0000 | 0 | 1.5512 |
| Q134 | contents | `numbering >= 0` | native | 133948 | 133948 | 100 | 0.0014 | 17.9251 | 0.0000 | 0 | 18.1307 |
| Q135 | contents | `numbering >= 0` | native | 133948 | 133948 | 100 | 0.0017 | 18.3782 | 0.0000 | 0 | 18.3893 |
| Q136 | contents | `numbering >= 0` | native | 133948 | 133948 | 100 | 0.0014 | 18.9978 | 0.0000 | 0 | 19.0077 |
| Q137 | contents | `entry = "00fx8ln651na0e3"` | client payload | 81 | 81 | 50 | 0.0012 | 0.1309 | 0.0000 | 0 | 0.7567 |
| Q138 | contents | `entry = "00fx8ln651na0e3"` | client payload | 81 | 81 | 50 | 0.0008 | 0.1155 | 0.0000 | 0 | 0.8463 |
| Q139 | contents | `entry = "00fx8ln651na0e3"` | native | 81 | 81 | 50 | 0.0006 | 0.0873 | 0.0000 | 0 | 0.1729 |
| Q140 | series | `entries:length >= 3` | native | 341 | 341 | 50 | 0.0011 | 18.4112 | 4.4678 | 2063 | 18.4172 |
| Q141 | entries | `FTS "Almanach" + year >= 1800 && year < 1850` | native | 823 | 823 | 50 | 0.0018 | 8.2750 | 7.9172 | 982 | 8.2847 |
| Q142 | entries | `FTS "Wien" + year = 1808` | native | 11 | 11 | 11 | 0.0011 | 0.2204 | 0.0767 | 12 | 0.2213 |
| Q143 | entries | `FTS "Taschenbuch" + language ?= "ger"` | native | 2057 | 2057 | 50 | 0.0010 | 69.9549 | 58.4765 | 7179 | 69.9822 |
| Q144 | contents | `FTS "Liebe" + year >= 1800 && year < 1850` | native | 3939 | 3939 | 50 | 0.0031 | 76.3373 | 37.5329 | 8570 | 76.3442 |
| Q145 | contents | `FTS "Lied" + contributors.type ?= "Autor:in"` | native | 40947 | 40947 | 50 | 0.0023 | 1360.8003 | 816.4910 | 178321 | 1360.8025 |
| Q146 | agents | `FTS "Goethe" + corporate_body = false` | native | 62 | 62 | 50 | 0.0021 | 6.8560 | 27.6641 | 579 | 6.8587 |
| Q147 | agents | `FTS "Müller" + data:exists = true && data:null = false` | native | 47 | 47 | 47 | 0.0016 | 34.4513 | 82.1550 | 4077 | 34.4531 |
| Q148 | items | `FTS "Original" + basis = true` | native | 4105 | 4105 | 50 | 0.0018 | 32.4692 | 8.1055 | 4105 | 32.4710 |
| Q149 | series | `FTS "Almanach" + entries:length >= 3 && @file.path ~ "data/series/"` | client filter | 95 | 95 | 50 | 0.0027 | 17.8661 | 5.0164 | 2189 | 17.8663 |
| Q150 | entries | `FTS "Almanach" + (edit_state = "Edited" \|\| edit_state = "Review") && year >= 1800 && !(places:length = 0) && @repository.root:exists = true` | client filter | 390 | 390 | 50 | 0.0038 | 23.6203 | 20.5859 | 2276 | 23.6207 |
