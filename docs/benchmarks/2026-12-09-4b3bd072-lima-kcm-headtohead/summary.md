### dep250

| metric | G | RS | RS/G |
|---|---|---|---|
| KCM-side Pss_Anon MiB (Go + Rust) | 38.81 (37.52-39.39) | 21.36 (21.34-21.84) | 0.55 |
| - Go KCM Pss_Anon MiB | 38.81 (37.52-39.39) | 16.79 (16.76-17.27) | 0.43 |
| - u7s-kcm Pss_Anon MiB | 0 (0-0) | 4.57 (4.55-4.6) | - |
| KCM-side Pss_Anon peak MiB | 38.82 (37.56-39.48) | 21.38 (21.36-21.85) | 0.55 |
| KCM-side AnonHugePages MiB | 0 (0-0) | 0 (0-0) | - |
| KCM-side Pss_File MiB | 59.57 (59.5-59.94) | 69.56 (69.51-69.81) | 1.17 |
| KCM-side fds (final) | 15 (15-15) | 23 (23-23) | 1.53 |
| KCM-side fds (peak) | 15 (15-15) | 24 (24-24) | 1.6 |
| KCM-side CPU s | 1.16 (1.12-1.32) | 0.68 (0.62-0.69) | 0.59 |
| - Go KCM CPU s | 1.16 (1.12-1.32) | 0.34 (0.31-0.34) | 0.29 |
| - u7s-kcm CPU s | 0 (0-0) | 0.34 (0.31-0.35) | - |
| KCM requests (total) | 304 (304-304) | 735 (726-735) | 2.42 |
| KCM requests/s over the window | 3.23 (3.2-3.23) | 8.86 (8.75-8.86) | 2.74 |
| s until all pods exist | 13 (13-15) | 3 (3-3) | 0.23 |
| window s | 94 (94-95) | 83 (83-83) | 0.88 |
| apiserver Pss_Anon MiB | 36.34 (35.3-46.69) | 47.7 (47.68-48.39) | 1.31 |
| apiserver CPU s | 3 (2.94-3.23) | 3.38 (3.18-3.44) | 1.13 |

### idle

| metric | G | RS | RS/G |
|---|---|---|---|
| KCM-side Pss_Anon MiB (Go + Rust) | 34.79 (33.92-35.18) | 17.28 (17.21-18.13) | 0.5 |
| - Go KCM Pss_Anon MiB | 34.79 (33.92-35.18) | 13.66 (13.57-14.48) | 0.39 |
| - u7s-kcm Pss_Anon MiB | 0 (0-0) | 3.64 (3.62-3.65) | - |
| KCM-side Pss_Anon peak MiB | 34.96 (34.02-35.32) | 17.3 (17.26-18.15) | 0.49 |
| KCM-side AnonHugePages MiB | 0 (0-0) | 0 (0-0) | - |
| KCM-side Pss_File MiB | 59.57 (59.57-59.82) | 69.51 (69.25-69.63) | 1.17 |
| KCM-side fds (final) | 15 (15-15) | 23 (23-23) | 1.53 |
| KCM-side fds (peak) | 15 (15-15) | 28 (28-28) | 1.87 |
| KCM-side CPU s | 0.49 (0.46-0.67) | 0.15 (0.13-0.19) | 0.31 |
| - Go KCM CPU s | 0.49 (0.46-0.67) | 0.06 (0.06-0.09) | 0.12 |
| - u7s-kcm CPU s | 0 (0-0) | 0.09 (0.07-0.1) | - |
| KCM requests (total) | 12 (12-12) | 6 (6-6) | 0.5 |
| KCM requests/s over the window | 0.2 (0.19-0.2) | 0.1 (0.1-0.1) | 0.5 |
| s until all pods exist | 0 (0-0) | 0 (0-0) | - |
| window s | 61 (61-62) | 61 (61-62) | 1 |
| apiserver Pss_Anon MiB | 19.42 (18.94-19.47) | 19.57 (19.2-19.59) | 1.01 |
| apiserver CPU s | 0.26 (0.26-0.28) | 0.25 (0.24-0.35) | 0.96 |

### restart1

| metric | G | RS | RS/G |
|---|---|---|---|
| KCM-side Pss_Anon MiB (Go + Rust) | 35.43 (35.41-36.53) | 19.66 (19.54-19.96) | 0.55 |
| - Go KCM Pss_Anon MiB | 35.43 (35.41-36.53) | 16.04 (15.98-16.27) | 0.45 |
| - u7s-kcm Pss_Anon MiB | 0 (0-0) | 3.62 (3.56-3.69) | - |
| KCM-side Pss_Anon peak MiB | 35.43 (35.41-37.04) | 19.71 (19.54-19.96) | 0.56 |
| KCM-side AnonHugePages MiB | 0 (0-0) | 0 (0-0) | - |
| KCM-side Pss_File MiB | 59.95 (59.44-60) | 69.76 (68.7-69.95) | 1.16 |
| KCM-side fds (final) | 15 (15-15) | 24 (24-24) | 1.6 |
| KCM-side fds (peak) | 15 (15-15) | 24 (24-24) | 1.6 |
| KCM-side CPU s | 1 (0.99-1.96) | 0.65 (0.57-0.69) | 0.65 |
| - Go KCM CPU s | 1 (0.99-1.96) | 0.39 (0.34-0.4) | 0.39 |
| - u7s-kcm CPU s | 0 (0-0) | 0.25 (0.23-0.3) | - |
| KCM requests (total) | 226 (218-342) | 658 (652-658) | 2.91 |
| KCM requests/s over the window | 2.83 (2.69-4.12) | 8.12 (8.05-8.12) | 2.87 |
| s until all pods exist | 0 (0-0) | 0 (0-0) | - |
| window s | 81 (80-83) | 81 (81-81) | 1 |
| apiserver Pss_Anon MiB | 47.97 (43.69-48.77) | 51.43 (51.25-53.44) | 1.07 |
| apiserver CPU s | 15.52 (14.64-19.04) | 16.94 (16.41-18.19) | 1.09 |

### restart2

| metric | G | RS | RS/G |
|---|---|---|---|
| KCM-side Pss_Anon MiB (Go + Rust) | 32.99 (32.79-34.53) | 18.85 (18.74-19.38) | 0.57 |
| - Go KCM Pss_Anon MiB | 32.99 (32.79-34.53) | 15.41 (15.39-15.57) | 0.47 |
| - u7s-kcm Pss_Anon MiB | 0 (0-0) | 3.44 (3.35-3.81) | - |
| KCM-side Pss_Anon peak MiB | 33.43 (33.05-34.55) | 18.88 (18.76-19.38) | 0.56 |
| KCM-side AnonHugePages MiB | 0 (0-0) | 0 (0-0) | - |
| KCM-side Pss_File MiB | 59.5 (59.38-60.13) | 68.7 (68.26-69.83) | 1.15 |
| KCM-side fds (final) | 15 (15-15) | 22 (22-22) | 1.47 |
| KCM-side fds (peak) | 15 (15-15) | 22 (22-22) | 1.47 |
| KCM-side CPU s | 1.17 (1.1-1.19) | 0.43 (0.41-0.55) | 0.37 |
| - Go KCM CPU s | 1.17 (1.1-1.19) | 0.26 (0.24-0.39) | 0.22 |
| - u7s-kcm CPU s | 0 (0-0) | 0.17 (0.16-0.17) | - |
| KCM requests (total) | 141 (136-157) | 260 (260-260) | 1.84 |
| KCM requests/s over the window | 1.76 (1.7-1.94) | 3.21 (3.21-3.21) | 1.82 |
| s until all pods exist | 0 (0-0) | 0 (0-0) | - |
| window s | 80 (80-81) | 81 (81-81) | 1.01 |
| apiserver Pss_Anon MiB | 47.97 (43.69-48.77) | 51.43 (51.26-53.45) | 1.07 |
| apiserver CPU s | 16.11 (15.25-19.58) | 17.54 (17.08-18.72) | 1.09 |

### sts2000

| metric | G | RS | RS/G |
|---|---|---|---|
| KCM-side Pss_Anon MiB (Go + Rust) | 61.79 (59.47-63.68) | 45.46 (45.41-45.75) | 0.74 |
| - Go KCM Pss_Anon MiB | 61.79 (59.47-63.68) | 27.96 (27.75-28.3) | 0.45 |
| - u7s-kcm Pss_Anon MiB | 0 (0-0) | 17.5 (17.45-17.66) | - |
| KCM-side Pss_Anon peak MiB | 63.27 (62.37-63.69) | 45.47 (45.46-45.75) | 0.72 |
| KCM-side AnonHugePages MiB | 0 (0-0) | 0 (0-0) | - |
| KCM-side Pss_File MiB | 59.5 (59.5-59.88) | 69.57 (68.82-70.13) | 1.17 |
| KCM-side fds (final) | 15 (15-15) | 25 (24-25) | 1.67 |
| KCM-side fds (peak) | 15 (15-15) | 27 (27-27) | 1.8 |
| KCM-side CPU s | 6.47 (6.45-6.5) | 2.39 (2.21-2.65) | 0.37 |
| - Go KCM CPU s | 6.47 (6.45-6.5) | 1.34 (1.26-1.51) | 0.21 |
| - u7s-kcm CPU s | 0 (0-0) | 1.05 (0.95-1.14) | - |
| KCM requests (total) | 2058 (2058-2058) | 8439 (8437-8545) | 4.1 |
| KCM requests/s over the window | 11.37 (11.31-11.37) | 91.71 (89.78-92.88) | 8.07 |
| s until all pods exist | 101 (100-101) | 11 (11-14) | 0.11 |
| window s | 181 (181-182) | 92 (92-94) | 0.51 |
| apiserver Pss_Anon MiB | 334.47 (294.23-339.56) | 207.43 (198.97-337.91) | 0.62 |
| apiserver CPU s | 31.28 (30.6-33.06) | 29.85 (26.85-30.24) | 0.95 |

### sts250

| metric | G | RS | RS/G |
|---|---|---|---|
| KCM-side Pss_Anon MiB (Go + Rust) | 39.7 (39.69-40.27) | 22.9 (22.61-23.1) | 0.58 |
| - Go KCM Pss_Anon MiB | 39.7 (39.69-40.27) | 17.11 (16.87-17.29) | 0.43 |
| - u7s-kcm Pss_Anon MiB | 0 (0-0) | 5.79 (5.74-5.81) | - |
| KCM-side Pss_Anon peak MiB | 40.27 (39.72-40.54) | 22.95 (22.61-23.15) | 0.57 |
| KCM-side AnonHugePages MiB | 0 (0-0) | 0 (0-0) | - |
| KCM-side Pss_File MiB | 59.56 (59.38-59.63) | 69.01 (68.38-69.63) | 1.16 |
| KCM-side fds (final) | 15 (15-15) | 22 (22-22) | 1.47 |
| KCM-side fds (peak) | 15 (15-15) | 23 (23-23) | 1.53 |
| KCM-side CPU s | 1.32 (1.27-1.35) | 0.76 (0.73-0.77) | 0.58 |
| - Go KCM CPU s | 1.32 (1.27-1.35) | 0.36 (0.35-0.36) | 0.27 |
| - u7s-kcm CPU s | 0 (0-0) | 0.4 (0.38-0.41) | - |
| KCM requests (total) | 296 (296-296) | 516 (511-520) | 1.74 |
| KCM requests/s over the window | 3.18 (3.15-3.18) | 6.22 (6.16-6.27) | 1.96 |
| s until all pods exist | 13 (13-14) | 2 (2-3) | 0.15 |
| window s | 93 (93-94) | 83 (83-83) | 0.89 |
| apiserver Pss_Anon MiB | 46.7 (39.31-48.54) | 51.05 (48.76-51.41) | 1.09 |
| apiserver CPU s | 3.42 (3.4-3.46) | 3.56 (3.3-3.62) | 1.04 |

