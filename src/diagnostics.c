#include <dispatch/dispatch.h>
#include <os/log.h>
#include <stdint.h>

static os_log_t usage;

static void create_usage_log(void *unused) {
    (void)unused;
    usage = os_log_create("local.elite-studio", "diagnostics");
}

void elite_diagnostic_event(const char *name, int name_len, const char *outcome,
                            int outcome_len, uint64_t elapsed_us, uint64_t count) {
    static dispatch_once_t once;
    dispatch_once_f(&once, NULL, create_usage_log);
    os_log_info(usage, "event=%{public}.*s outcome=%{public}.*s elapsed_us=%{public}llu count=%{public}llu",
                name_len, name, outcome_len, outcome,
                (unsigned long long)elapsed_us, (unsigned long long)count);
}
