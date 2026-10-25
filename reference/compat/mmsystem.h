// SPDX-License-Identifier: AGPL-3.0-or-later
// 上游只用 PWAV 的 waveOut 回放，离线参考不需要。
#pragma once
#include "windows.h"
#ifndef DWORD_PTR
#define DWORD_PTR uintptr_t
#endif
typedef struct { WORD wFormatTag; WORD nChannels; DWORD nSamplesPerSec; DWORD nAvgBytesPerSec; WORD nBlockAlign; WORD wBitsPerSample; WORD cbSize; } WAVEFORMATEX;
typedef struct { WAVEFORMATEX wfx; } *LPWAVEFORMATEX;
typedef char *HPSTR;
typedef void *HMMIO;
typedef struct { DWORD ckid; DWORD cksize; DWORD dwDataOffset; DWORD dwFlags; } MMCKINFO;
typedef struct wavehdr_tag { LPSTR lpData; DWORD dwBufferLength; DWORD dwBytesRecorded; DWORD_PTR dwUser; DWORD dwFlags; DWORD dwLoops; struct wavehdr_tag *lpNext; DWORD_PTR reserved; } WAVEHDR, *LPWAVEHDR;
typedef void *HWAVEOUT;
typedef void *HWAVEIN;
