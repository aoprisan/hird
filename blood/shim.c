/* The few SQLite calls the Blood `hird` makes, with handles as int64 so
 * no pointer crosses into Blood. Text and blobs are copied both ways. */
#include "vendor/sqlite3.h"
#include <stdint.h>
#include <string.h>

#define DB(h) ((sqlite3 *)(intptr_t)(h))
#define ST(h) ((sqlite3_stmt *)(intptr_t)(h))

/* Opens the file at the path, creating an empty one if there is none. Returns 0
 * when that cannot be done. The pragmas are the ones db.rs sets. */
int64_t hs_open(const uint8_t *path, size_t n) {
  char name[4096];
  sqlite3 *db = 0;
  if (n >= sizeof name) return 0;
  memcpy(name, path, n);
  name[n] = 0;
  if (sqlite3_open_v2(name, &db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, 0) != SQLITE_OK) {
    sqlite3_close(db);
    return 0;
  }
  sqlite3_busy_timeout(db, 5000);
  sqlite3_exec(db, "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON", 0, 0, 0);
  return (int64_t)(intptr_t)db;
}

int64_t hs_error(int64_t db, uint8_t *out, size_t cap) {
  const char *msg = sqlite3_errmsg(DB(db));
  size_t n = strlen(msg);
  if (n > cap) n = cap;
  memcpy(out, msg, n);
  return (int64_t)n;
}

int64_t hs_prepare(int64_t db, const uint8_t *sql, size_t n) {
  sqlite3_stmt *st = 0;
  if (sqlite3_prepare_v2(DB(db), (const char *)sql, (int)n, &st, 0) != SQLITE_OK) return 0;
  return (int64_t)(intptr_t)st;
}

int32_t hs_bind_null(int64_t st, int32_t i) { return sqlite3_bind_null(ST(st), i); }
int32_t hs_bind_int(int64_t st, int32_t i, int64_t v) { return sqlite3_bind_int64(ST(st), i, v); }
int32_t hs_bind_text(int64_t st, int32_t i, const uint8_t *s, size_t n) {
  return sqlite3_bind_text(ST(st), i, n ? (const char *)s : "", (int)n, SQLITE_TRANSIENT);
}
int32_t hs_bind_blob(int64_t st, int32_t i, const uint8_t *s, size_t n) {
  return sqlite3_bind_blob(ST(st), i, n ? (const void *)s : "", (int)n, SQLITE_TRANSIENT);
}

int32_t hs_step(int64_t st) { return sqlite3_step(ST(st)); }
int32_t hs_columns(int64_t st) { return sqlite3_column_count(ST(st)); }
int32_t hs_type(int64_t st, int32_t i) { return sqlite3_column_type(ST(st), i); }
int64_t hs_int(int64_t st, int32_t i) { return sqlite3_column_int64(ST(st), i); }

/* Length first, then the bytes into a buffer of exactly that length. */
int64_t hs_len(int64_t st, int32_t i) {
  (void)sqlite3_column_blob(ST(st), i);
  return sqlite3_column_bytes(ST(st), i);
}
void hs_copy(int64_t st, int32_t i, uint8_t *out, size_t cap) {
  const void *p = sqlite3_column_blob(ST(st), i);
  size_t n = (size_t)sqlite3_column_bytes(ST(st), i);
  if (p && n <= cap) memcpy(out, p, n);
}

/* Runs a script of several statements; 0 when all of it ran. */
int32_t hs_script(int64_t db, const uint8_t *sql, size_t n) {
  char *text = sqlite3_malloc64(n + 1);
  int rc;
  if (!text) return SQLITE_NOMEM;
  memcpy(text, sql, n);
  text[n] = 0;
  rc = sqlite3_exec(DB(db), text, 0, 0, 0);
  sqlite3_free(text);
  return rc;
}

void hs_finalize(int64_t st) { sqlite3_finalize(ST(st)); }
int64_t hs_changes(int64_t db) { return sqlite3_changes64(DB(db)); }

/* The path of the running program, unresolved; its length, or 0. */
#ifdef __APPLE__
#include <mach-o/dyld.h>
int64_t hs_this_binary(uint8_t *out, size_t cap) {
  uint32_t n = (uint32_t)cap;
  return _NSGetExecutablePath((char *)out, &n) == 0 ? (int64_t)strlen((char *)out) : 0;
}
#else
#include <unistd.h>
int64_t hs_this_binary(uint8_t *out, size_t cap) {
  ssize_t n = readlink("/proc/self/exe", (char *)out, cap);
  return n > 0 && (size_t)n < cap ? (int64_t)n : 0;
}
#endif
