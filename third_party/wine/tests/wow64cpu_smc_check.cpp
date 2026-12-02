// Exercises 32-bit WoW64 transitions under Rosetta 2 with self-modifying JIT code and concurrent
// thread suspension (SIGUSR1 delivery). A check of cranvr's Wine build (patch 0014).
//
// Stock Wine 11.10 switches modes in wow64cpu.dll with far jumps (ljmp). Under Rosetta 2, signals
// during a 32-to-64 or 64-to-32 far jump and self-modifying 32-bit code crash the process. Patch
// 0014 uses lcall and lretq under Rosetta 2.
//
// Usage: wow64cpu_smc_check.exe
// Prints "wow64cpu_smc_check: PASS" or "wow64cpu_smc_check: FAIL" with the reason.

#include <windows.h>

#include <atomic>
#include <cstdint>
#include <cstdio>
#include <cstring>

static_assert(sizeof(void *) == 4, "wow64cpu_smc_check must be built as a 32-bit x86 PE");

namespace {

using StubFn = uint32_t(__cdecl *)();

constexpr int kWorkerCount = 3;
constexpr int kIterationsPerWorker = 400;
constexpr int kSuspendSamples = 1200;

struct WorkerState {
    uint32_t seed;
    std::atomic<bool> failed{false};
    std::atomic<bool> done{false};
};

DWORD WINAPI WorkerProc(LPVOID param) {
    auto *state = static_cast<WorkerState *>(param);
    uint8_t *code = static_cast<uint8_t *>(
        VirtualAlloc(nullptr, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE));
    if (!code) {
        state->failed.store(true);
        state->done.store(true);
        return 1;
    }

    for (int i = 0; i < kIterationsPerWorker; ++i) {
        const uint32_t expected = state->seed ^ (static_cast<uint32_t>(i) * 2654435761u);
        // mov eax, imm32; ret
        code[0] = 0xB8;
        std::memcpy(code + 1, &expected, sizeof(expected));
        code[5] = 0xC3;
        FlushInstructionCache(GetCurrentProcess(), code, 6);

        const uint32_t actual = reinterpret_cast<StubFn>(code)();
        if (actual != expected) {
            state->failed.store(true);
            break;
        }

        LARGE_INTEGER counter = {};
        QueryPerformanceCounter(&counter);
        SwitchToThread();
    }

    VirtualFree(code, 0, MEM_RELEASE);
    state->done.store(true);
    return state->failed.load() ? 1 : 0;
}

}  // namespace

int main() {
    WorkerState states[kWorkerCount];
    HANDLE threads[kWorkerCount] = {};

    for (int i = 0; i < kWorkerCount; ++i) {
        states[i].seed = 0x12345678u + static_cast<uint32_t>(i) * 0x11111111u;
        threads[i] = CreateThread(nullptr, 0, WorkerProc, &states[i], 0, nullptr);
        if (!threads[i]) {
            std::printf("wow64cpu_smc_check: FAIL: CreateThread failed (%lu)\n", GetLastError());
            return 1;
        }
    }

    // Repeatedly suspend and read context while workers execute syscalls and self-modifying stubs.
    // This triggers SIGUSR1 across WoW64 transitions (CW HACK 20760).
    for (int sample = 0; sample < kSuspendSamples; ++sample) {
        bool any_alive = false;
        for (int i = 0; i < kWorkerCount; ++i) {
            if (states[i].done.load()) {
                continue;
            }
            any_alive = true;
            if (SuspendThread(threads[i]) != static_cast<DWORD>(-1)) {
                CONTEXT ctx = {};
                ctx.ContextFlags = CONTEXT_CONTROL;
                GetThreadContext(threads[i], &ctx);
                ResumeThread(threads[i]);
            }
        }
        if (!any_alive) {
            break;
        }
        SwitchToThread();
    }

    const DWORD wait_rc = WaitForMultipleObjects(kWorkerCount, threads, TRUE, 30000);
    for (int i = 0; i < kWorkerCount; ++i) {
        CloseHandle(threads[i]);
    }
    if (wait_rc != WAIT_OBJECT_0) {
        std::printf("wow64cpu_smc_check: FAIL: workers did not finish (%lu)\n", wait_rc);
        return 1;
    }
    for (int i = 0; i < kWorkerCount; ++i) {
        if (states[i].failed.load()) {
            std::printf("wow64cpu_smc_check: FAIL: worker %d returned a wrong value\n", i);
            return 1;
        }
    }

    std::printf("wow64cpu_smc_check: PASS\n");
    return 0;
}
