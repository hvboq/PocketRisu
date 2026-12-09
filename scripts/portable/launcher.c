/*
 * RisuAI NodeOnly — Windows portable launcher
 * Compiled with: gcc -municode -O2 -o RisuAI.exe launcher.c launcher.res -lshell32
 * Note: -municode already defines UNICODE and _UNICODE
 */
#include <windows.h>
#include <shellapi.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

static void wait_for_enter(void) {
    wprintf(L"Press Enter to exit...\n");
    fflush(stdout);
    (void)getwchar();
}

int wmain(void) {
    WCHAR dir[MAX_PATH], buf[MAX_PATH + 32], cmd[MAX_PATH * 3 + 64], port[16];

    /* Determine portable root (directory containing this exe) */
    DWORD len = GetModuleFileNameW(NULL, dir, MAX_PATH);
    if (len == 0 || len >= MAX_PATH) {
        wprintf(L"[Error] Failed to resolve executable path.\n");
        wait_for_enter();
        return 1;
    }
    WCHAR *sep = wcsrchr(dir, L'\\');
    if (sep) *sep = L'\0';

    SetConsoleTitleW(L"PocketRisu");
    if (!SetCurrentDirectoryW(dir)) {
        wprintf(L"[Error] Failed to set working directory (error %lu).\n",
                GetLastError());
        wait_for_enter();
        return 1;
    }

    /* PORT: honour valid existing env var (1-65535), default to 6001 */
    DWORD portLen = GetEnvironmentVariableW(L"PORT", port, 16);
    int validPort = (portLen > 0 && portLen < 16);
    if (validPort) {
        for (DWORD i = 0; i < portLen; i++) {
            if (port[i] < L'0' || port[i] > L'9') {
                validPort = 0;
                break;
            }
        }
        if (validPort) {
            unsigned long parsedPort = wcstoul(port, NULL, 10);
            if (parsedPort == 0 || parsedPort > 65535) validPort = 0;
        }
    }
    if (!validPort) wcscpy(port, L"6001");
    SetEnvironmentVariableW(L"PORT", port);

    /* Prefer Rust backend (bin\pocketrisu-server.exe) unless POCKETRISU_BACKEND=node */
    WCHAR backend[32];
    int useRust = 1;
    DWORD backendLen = GetEnvironmentVariableW(L"POCKETRISU_BACKEND", backend, 32);
    if (backendLen > 0 && backendLen < 32 && _wcsicmp(backend, L"node") == 0) {
        useRust = 0;
    }

    int launchRust = 0;
    size_t bufCap = sizeof(buf) / sizeof(buf[0]);
    size_t cmdCap = sizeof(cmd) / sizeof(cmd[0]);
    if (useRust) {
        int rn = swprintf(buf, bufCap, L"%ls\\bin\\pocketrisu-server.exe", dir);
        if (rn >= 0 && (size_t)rn < bufCap &&
            GetFileAttributesW(buf) != INVALID_FILE_ATTRIBUTES) {
            int cn = swprintf(cmd, cmdCap, L"\"%ls\\bin\\pocketrisu-server.exe\"", dir);
            if (cn < 0 || (size_t)cn >= cmdCap) {
                wprintf(L"[Error] Launch command line is too long.\n");
                wait_for_enter();
                return 1;
            }
            launchRust = 1;
        }
    }

    if (!launchRust) {
        /* Fallback: verify bin\node.exe exists and build node launch command */
        int n = swprintf(buf, bufCap, L"%ls\\bin\\node.exe", dir);
        if (n < 0 || (size_t)n >= bufCap) {
            wprintf(L"[Error] Executable path is too long.\n");
            wait_for_enter();
            return 1;
        }
        if (GetFileAttributesW(buf) == INVALID_FILE_ATTRIBUTES) {
            wprintf(L"[Error] bin\\node.exe not found.\n");
            wait_for_enter();
            return 1;
        }
        n = swprintf(cmd, cmdCap,
                     L"\"%ls\\bin\\node.exe\" \"%ls\\server\\node\\server.cjs\"",
                     dir, dir);
        if (n < 0 || (size_t)n >= cmdCap) {
            wprintf(L"[Error] Launch command line is too long.\n");
            wait_for_enter();
            return 1;
        }
    }

    /* Open default browser */
    {
        int n = swprintf(buf, bufCap, L"http://localhost:%ls", port);
        if (n >= 0 && (size_t)n < bufCap) {
            ShellExecuteW(NULL, L"open", buf, NULL, NULL, SW_SHOWNORMAL);
        }
    }

    STARTUPINFOW si;
    PROCESS_INFORMATION pi;
    ZeroMemory(&si, sizeof(si));
    si.cb = sizeof(si);
    ZeroMemory(&pi, sizeof(pi));

    if (!CreateProcessW(NULL, cmd, NULL, NULL, TRUE, 0, NULL, dir, &si, &pi)) {
        wprintf(L"[Error] Failed to start server (error %lu).\n",
                GetLastError());
        wait_for_enter();
        return 1;
    }

    WaitForSingleObject(pi.hProcess, INFINITE);
    CloseHandle(pi.hProcess);
    CloseHandle(pi.hThread);

    wait_for_enter();
    return 0;
}
