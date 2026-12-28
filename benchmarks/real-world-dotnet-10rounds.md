# 10-Round Alternating A/B Benchmark (Real-World .NET / Native-Interop Library)

## Methodology

- **Task**: Fix 26 failing unit tests out of 643 in a production `.NET` / native-interop library (replace broken native operator calls with pure C# / managed equivalents where needed).
- **Constraints**: Identical prompt, locked test suite (0 test files modified), repository hard-reset (`git reset --hard && git clean -fd`) before every single run, fresh archived session per run.
- **Design**: 10 alternating rounds (`A1 -> B1 -> A2 -> B2 -> ... -> A10 -> B10`, 20 runs total) to cancel out time-of-day latency and load variance.
- **Agent & Model**: `OpenCode` (`build` mode), `DeepSeek-Flash` (`DeepSeek-V4.1-Flash`).
- **Groups**:
  - **Group A (Baseline)**: OpenCode built-in tools only (`shell`, `read`, `grep`, `glob`, `edit`, `write`).
  - **Group B (`hush`)**: `hush v2.1.22` MCP only (`exec`, `edit`, `write`; `--max-chars 20480 --max-total-chars 51200`, `codemode: false`, built-in tools disabled, `~/.hush/config.json` with `allow_all: true` matching OpenCode permissions).
- **Cost Model**: Official DeepSeek-V4.1-Flash **Peak USD** rates (`$0.30` / 1M uncached input, `$0.006` / 1M cache hit, `$1.20` / 1M output + reasoning; off-peak rates are exactly 50%).

## Aggregate Summary (Passing Runs: A = 10/10, B = 9/10)

| Metric | Group A Mean | Group B Mean (`hush`) | Mean Delta | Group A Median | Group B Median (`hush`) | Median Delta |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| **Grand Total Tokens** | 6,347,642 | **4,423,836** | **-30.3%** | 5,220,124 | **4,596,857** | **-11.9%** |
| **Uncached Input Tokens** | 178,574 | **133,748** | **-25.1%** | 175,050 | **131,990** | **-24.6%** |
| **Cache Read Tokens** | 6,131,494 | **4,255,218** | **-30.6%** | 5,021,888 | **4,430,848** | **-11.8%** |
| **Output + Reasoning Tokens** | 37,574 | **34,870** | **-7.2%** | 36,860 | **34,296** | **-7.0%** |
| **Final Context Window** | 217,953 | **170,657** | **-21.7%** | 222,627 | **170,593** | **-23.4%** |
| **Tool Output Chars** | 465,872 | **385,574** | **-17.2%** | 468,251 | **387,143** | **-17.3%** |
| **Steps** | 44.1 | **41.2** | **-6.5%** | 40.0 | **46.0** | **+15.0%** |
| **Wall-Clock Time (s)** | 386.8 | **318.3** | **-17.7%** | 338.4 | **328.6** | **-2.9%** |
| **Input Cost (USD, Peak)** | $0.0904 | **$0.0657** | **-27.3%** | $0.0868 | **$0.0674** | **-22.4%** |
| **Total Cost (USD, Peak)** | $0.1354 | **$0.1075** | **-20.6%** | $0.1228 | **$0.1133** | **-7.8%** |

## All 20 Runs (Group A: 10 Runs, Group B: 10 Runs)

| Round | Group | Status | Time (s) | Steps | Tools | Out Chars | Uncached In | Cache Read | Out + Reas | Grand Total | Final Context | Input Cost (USD) | Total Cost (USD) |
| ---: | :---: | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | A | PASS | 739.1 | 75 | 186 | 517,077 | 191,610 | 11,981,824 | 59,581 | 12,233,015 | 251,533 | $0.1294 | $0.2009 |
| 1 | B | PASS | 328.6 | 48 | 101 | 344,884 | 122,287 | 5,112,192 | 40,128 | 5,274,607 | 162,711 | $0.0674 | $0.1155 |
| 2 | A | PASS | 467.0 | 52 | 111 | 630,749 | 233,048 | 8,894,848 | 45,930 | 9,173,826 | 281,021 | $0.1233 | $0.1784 |
| 2 | B | PASS | 276.0 | 47 | 129 | 328,358 | 110,558 | 3,648,768 | 25,665 | 3,784,991 | 138,672 | $0.0551 | $0.0859 |
| 3 | A | PASS | 243.7 | 38 | 91 | 492,663 | 209,900 | 5,498,496 | 22,647 | 5,731,043 | 234,928 | $0.0960 | $0.1231 |
| 3 | B | PASS | 264.6 | 46 | 122 | 409,477 | 137,637 | 4,430,848 | 28,372 | 4,596,857 | 168,028 | $0.0679 | $0.1019 |
| 4 | A | PASS | 387.4 | 44 | 111 | 402,267 | 150,186 | 5,163,520 | 39,205 | 5,352,911 | 191,200 | $0.0760 | $0.1231 |
| 4 | B | PASS | 372.6 | 30 | 90 | 387,143 | 131,990 | 3,393,536 | 44,414 | 3,569,940 | 179,017 | $0.0600 | $0.1133 |
| 5 | A | PASS | 577.6 | 62 | 137 | 470,413 | 177,663 | 8,724,096 | 61,611 | 8,963,370 | 236,650 | $0.1056 | $0.1796 |
| 5 | B | FAIL | 342.9 | 46 | 125 | 402,107 | 143,817 | 5,604,736 | 45,261 | 5,793,814 | 190,704 | $0.0768 | $0.1311 |
| 6 | A | PASS | 200.2 | 27 | 82 | 553,847 | 227,783 | 4,050,816 | 22,561 | 4,301,160 | 254,138 | $0.0926 | $0.1197 |
| 6 | B | PASS | 362.1 | 47 | 123 | 365,465 | 129,373 | 5,420,928 | 41,746 | 5,592,047 | 172,733 | $0.0713 | $0.1214 |
| 7 | A | PASS | 267.7 | 39 | 94 | 415,227 | 154,021 | 4,502,272 | 23,805 | 4,680,098 | 180,211 | $0.0732 | $0.1018 |
| 7 | B | PASS | 369.6 | 53 | 122 | 366,281 | 131,238 | 5,401,984 | 38,050 | 5,571,272 | 170,593 | $0.0718 | $0.1174 |
| 8 | A | PASS | 323.7 | 35 | 81 | 466,089 | 172,436 | 4,880,256 | 34,645 | 5,087,337 | 210,326 | $0.0810 | $0.1226 |
| 8 | B | PASS | 313.9 | 45 | 161 | 452,227 | 158,664 | 5,087,488 | 34,296 | 5,280,448 | 194,921 | $0.0781 | $0.1193 |
| 9 | A | PASS | 353.0 | 41 | 94 | 334,965 | 127,282 | 4,614,400 | 39,075 | 4,780,757 | 169,236 | $0.0659 | $0.1128 |
| 9 | B | PASS | 337.3 | 30 | 95 | 422,870 | 148,841 | 3,006,592 | 33,043 | 3,188,476 | 185,107 | $0.0627 | $0.1023 |
| 10 | A | PASS | 308.3 | 28 | 63 | 375,428 | 141,806 | 3,004,416 | 26,681 | 3,172,903 | 170,284 | $0.0606 | $0.0926 |
| 10 | B | PASS | 239.8 | 25 | 79 | 393,461 | 133,141 | 2,794,624 | 28,118 | 2,955,883 | 164,129 | $0.0567 | $0.0905 |

> Note: `R05-B` modified 5 production files (0 test files touched) and exited cleanly, but left 1 failing test during verification and is excluded from the passing-run aggregate above.
