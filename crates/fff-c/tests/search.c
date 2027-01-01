#define _DEFAULT_SOURCE
#include <fff.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "%s:%d: %s failed\n", __FILE__, __LINE__, #expr); exit(1); \
} } while (0)

static char root[] = "/tmp/fff-search-XXXXXX";
static char dir[128], file[128], other[128], snapshot[128];
static const char sample[] = "start\nfn Kestrel() {}\nnext\nkestrel();\nKestrel();\n";

static void cleanup(void) {
    unlink(snapshot);
    unlink(other);
    unlink(file);
    rmdir(dir);
    rmdir(root);
}

static void *take(FffResult *r) {
    CHECK(r && r->success && !r->error && r->handle);
    CHECK(fff_result_get_success(r) && !fff_result_get_error(r));
    void *handle = fff_result_get_handle(r);
    CHECK(handle == r->handle);
    fff_free_result(r);
    return handle;
}

static int64_t take_int(FffResult *r) {
    CHECK(r && r->success && !r->error);
    int64_t value = fff_result_get_int_value(r);
    CHECK(value == r->int_value);
    fff_free_result(r);
    return value;
}

#define expect_error(result) check_error(result, __LINE__)
static void check_error(FffResult *r, int line) {
    if (!r || r->success) fprintf(stderr, "line %d expected an error\n", line);
    CHECK(r && !r->success && r->error && r->error[0] && !r->handle);
    CHECK(!fff_result_get_success(r) && fff_result_get_error(r) == r->error);
    fff_free_result(r);
}

#define expect_count(result, want) check_count(result, want, __LINE__)
static void check_count(FffResult *r, uint32_t want, int line) {
    FffGrepResult *hits = take(r);
    if (hits->count != want) fprintf(stderr, "line %d expected %u hits, got %u\n", line, want, hits->count);
    CHECK(hits->count == want);
    fff_free_grep_result(hits);
}

static void legacy_constructors(void) {
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
    void *first = take(fff_create_instance(root, NULL, NULL, false, false, false, false, false));
    void *second = take(fff_create_instance2(dir, NULL, NULL, false, true, false, false, false,
                                             NULL, NULL, 1, 1024, 6));
#pragma GCC diagnostic pop
    CHECK(take_int(fff_wait_for_indexing_complete(first, 5000)) == 1);
    CHECK(take_int(fff_wait_for_indexing_complete(second, 5000)) == 1);
    CHECK(take_int(fff_layer_file_count(first, 0)) == 2);
    fff_destroy(first);
    CHECK(take_int(fff_layer_file_count(second, 0)) == 1);
    expect_count(fff_live_grep(second, "start", 0, 0, 0, false, 0, 0, 0, 0, 0, 0), 0);
    take_int(fff_restart_index(second, root));
    CHECK(take_int(fff_wait_for_indexing_complete(second, 5000)) == 1);
    CHECK(take_int(fff_layer_file_count(second, 0)) == 2);
    expect_count(fff_live_grep(second, "start", 0, 0, 0, false, 0, 0, 0, 0, 0, 0), 1);
    fff_destroy(second);
}

static void file_search(void *picker) {
    expect_error(fff_glob(picker, "", NULL, 1, 0, 10));
    FffSearchResult *files = take(fff_search(picker, "", NULL, 1, 0, 10, 0, 0));
    CHECK(files->count == 2);
    fff_free_search_result(files);

    files = take(fff_glob(picker, "**/*.rs", NULL, 1, 0, 10));
    CHECK(files->count == 1);
    const FffFileItem *first = fff_search_result_get_item(files, 0);
    CHECK(first && !strcmp(first->relative_path, "src/needle.rs"));
    CHECK(first->size == sizeof(sample) - 1);
    CHECK(!fff_search_result_get_item(files, 1));
    fff_free_search_result(files);

    files = take(fff_search(picker, "needle.rs:3:2", NULL, 1, 0, 10, 0, 0));
    CHECK(files->count == 1 && files->location.tag == 2);
    CHECK(files->location.line == 3 && files->location.col == 2);
    CHECK(fff_search_result_get_score(files, 0) == files->scores && files->scores);
    CHECK(!fff_search_result_get_score(files, UINT32_MAX));
    fff_free_search_result(files);
    files = take(fff_search(picker, "needle.rs:9", NULL, 1, 0, 10, 0, 0));
    CHECK(files->location.tag == 1 && files->location.line == 9);
    fff_free_search_result(files);

    FffDirSearchResult *dirs = take(fff_search_directories(picker, "src", NULL, 1, 0, 10));
    CHECK(dirs->count == 1);
    CHECK(fff_dir_search_result_get_item(dirs, 0) == dirs->items && dirs->items);
    CHECK(fff_dir_search_result_get_score(dirs, 0) == dirs->scores && dirs->scores);
    CHECK(!fff_dir_search_result_get_item(dirs, 1));
    CHECK(!fff_dir_search_result_get_score(dirs, 1));
    fff_free_dir_search_result(dirs);

    FffMixedSearchResult *mixed = take(fff_search_mixed(picker, "needle", NULL, 1, 0, 10, 0, 0));
    CHECK(mixed->count == 1);
    CHECK(fff_mixed_search_result_get_item(mixed, 0) == mixed->items && mixed->items);
    CHECK(fff_mixed_search_result_get_score(mixed, 0) == mixed->scores && mixed->scores);
    CHECK(!fff_mixed_search_result_get_item(mixed, 1));
    CHECK(!fff_mixed_search_result_get_score(mixed, 1));
    fff_free_mixed_search_result(mixed);

    mixed = take(fff_search_mixed(picker, "src", NULL, 1, 0, 10, 0, 0));
    int found = 0;
    for (uint32_t i = 0; i < mixed->count; i++) {
        const FffMixedItem *item = fff_mixed_search_result_get_item(mixed, i);
        if (item && item->item_type == 1) {
            CHECK(item->relative_path && item->display_name && item->git_status);
            CHECK(!strcmp(item->display_name, "src/"));
            found = 1;
        }
    }
    CHECK(found);
    fff_free_mixed_search_result(mixed);
}

static void check_context(FffResult *r) {
    FffGrepResult *hits = take(r);
    CHECK(hits->count == 1);
    const FffGrepMatch *hit = fff_grep_result_get_match(hits, 0);
    CHECK(hit && hit->line_number == 2 && hit->byte_offset == 6 && hit->col == 3);
    CHECK(!strcmp(hit->line_content, "fn Kestrel() {}"));
    CHECK(fff_grep_match_get_context_before_count(hit) == 1);
    CHECK(fff_grep_match_get_context_after_count(hit) == 1);
    CHECK(!strcmp(fff_grep_match_get_context_before(hit, 0), "start"));
    CHECK(!strcmp(fff_grep_match_get_context_after(hit, 0), "next"));
    CHECK(!fff_grep_match_get_context_before(hit, 1));
    CHECK(!fff_grep_match_get_context_after(hit, 1));
    CHECK(fff_grep_match_get_match_ranges_count(hit) == 1);
    const FffMatchRange *range = fff_grep_match_get_match_range(hit, 0);
    CHECK(range && range->start == 3 && range->end == 10);
    CHECK(!fff_grep_match_get_match_range(hit, 1));
    CHECK(!fff_grep_result_get_match(hits, 1));
    fff_free_grep_result(hits);
}

static void grep_search(void *picker) {
    const char *q = "kestrel";
    const char *patterns = "kestrel\nabsent";
    FffGrepResult *fuzzy = take(fff_live_grep(picker, q, 2, 0, 0, true, 0, 0, 0, 0, 0, 0));
    CHECK(fuzzy->count > 0 && fff_grep_match_get_has_fuzzy_score(fff_grep_result_get_match(fuzzy, 0)));
    fff_free_grep_result(fuzzy);
    check_context(fff_live_grep(picker, "Kest[re]+l", 1, 0, 1, false, 0, 0, 0, 1, 1, 0));
    check_context(fff_multi_grep(picker, patterns, "*.rs", 0, 1, true, 0, 0, 0, 1, 1, 0));
    expect_count(fff_live_grep(picker, q, 0, 0, 0, false, 0, 0, 0, 0, 0, 0), 1);
    expect_count(fff_live_grep(picker, q, 0, 0, 0, true, 0, 0, 0, 0, 0, 0), 3);
    expect_count(fff_live_grep(picker, q, 0, 2, 0, true, 0, 0, 0, 0, 0, 0), 0);
    expect_count(fff_live_grep(picker, q, 0, 0, 0, true, 2, 0, 0, 0, 0, 0), 0);
    expect_count(fff_live_grep(picker, "start", 0, 0, 0, true, 0, 0, 0, 0, 0, 0), 2);
    expect_count(fff_live_grep_ex(picker, "start", 0, 0, 0, true, 0, 1, 0, false, 0, 0, 0), 1);
    expect_count(fff_multi_grep(picker, patterns, NULL, 0, 0, false, 0, 0, 0, 0, 0, 0), 1);
    expect_count(fff_multi_grep(picker, patterns, "*.lua", 0, 0, true, 0, 0, 0, 0, 0, 0), 0);
    expect_count(fff_multi_grep(picker, patterns, NULL, 2, 0, true, 0, 0, 0, 0, 0, 0), 0);
    expect_count(fff_multi_grep(picker, patterns, NULL, 0, 0, true, 2, 0, 0, 0, 0, 0), 0);
    expect_count(fff_multi_grep_ex(picker, "start\nabsent", NULL, 0, 0, true, 0, 1, 0, false, 0, 0, 0), 1);
    expect_count(fff_live_grep(picker, q, 0, 0, 0, true, 0, 0, 0, 0, 0, 2), 1);
    expect_count(fff_multi_grep(picker, patterns, NULL, 0, 0, true, 0, 0, 0, 0, 0, 3), 2);
    expect_error(fff_multi_grep(picker, "\n", NULL, 0, 0, false, 0, 0, 0, 0, 0, 0));
    expect_error(fff_live_grep(picker, q, 0, 0, 0, true, 0, 0, 0, 0, 0, 4));
    FffGrepResult *fallback = take(fff_live_grep(picker, "[", 1, 0, 0, false, 0, 0, 0, 0, 0, 0));
    CHECK(fff_grep_result_get_regex_fallback_error(fallback));
    fff_free_grep_result(fallback);
}

int main(void) {
    CHECK(mkdtemp(root));
    CHECK(atexit(cleanup) == 0);
    snprintf(dir, sizeof(dir), "%s/src", root);
    snprintf(file, sizeof(file), "%s/src/needle.rs", root);
    snprintf(other, sizeof(other), "%s/other.txt", root);
    snprintf(snapshot, sizeof(snapshot), "%s/saved.fff", root);
    CHECK(mkdir(dir, 0700) == 0);
    FILE *out = fopen(file, "w");
    CHECK(out && fputs(sample, out) >= 0 && fclose(out) == 0);
    out = fopen(other, "w");
    CHECK(out && fputs("start\n", out) >= 0 && fclose(out) == 0);

    legacy_constructors();
    FffCreateOptions opts = {.version = FFF_CREATE_OPTIONS_VERSION, .base_path = ""};
    expect_error(fff_create_instance_with(&opts));
    opts.base_path = file;
    expect_error(fff_create_instance_with(&opts));
    opts.base_path = root;
    void *picker = take(fff_create_instance_with(&opts));
    CHECK(take_int(fff_wait_for_scan(picker, 5000)) == 1);
    char *base = take(fff_get_base_path(picker));
    CHECK(strstr(base, root));
    CHECK(fff_ptr_offset(base, 2) == base + 2 && !fff_ptr_offset(NULL, 2));
    fff_free_string(base);
    char *health = take(fff_health_check(picker, root));
    CHECK(strstr(health, "\"version\""));
    fff_free_string(health);
    char *layers = take(fff_layer_list(picker));
    CHECK(layers[0] == '[');
    fff_free_string(layers);
    CHECK(take_int(fff_layer_file_count(picker, 0)) == 2);
    expect_error(fff_track_query(picker, NULL, file));
    expect_error(fff_get_historical_query(NULL, 0));
    expect_error(fff_restart_index(picker, file));
    expect_error(fff_wait_for_watcher(NULL, 1));
    expect_error(fff_refresh_git_status(NULL));
    expect_error(fff_scan_files(NULL));
    file_search(picker);
    grep_search(picker);
    CHECK(take_int(fff_wait_for_indexing_complete(picker, 5000)) == 1);
    CHECK(take_int(fff_layer_save(picker, 0, snapshot)) > 0);
    CHECK(take_int(fff_base_load(picker, snapshot)) == 2);
    CHECK(take_int(fff_wait_for_indexing_complete(picker, 5000)) == 1);
    grep_search(picker);
    CHECK(take_int(fff_layer_load(picker, snapshot)) > 0);
    take_int(fff_restart_index(picker, dir));
    CHECK(take_int(fff_wait_for_indexing_complete(picker, 5000)) == 1);
    CHECK(take_int(fff_layer_file_count(picker, 0)) == 1);
    fff_destroy(picker);
    fprintf(stderr, "Search API passed\n");
    return 0;
}
