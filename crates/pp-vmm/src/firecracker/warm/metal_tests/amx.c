// Asks for AMX the way libraries do. If it is offered, uses it for the first time
// on every CPU while other work forces task switches, and checks the data.
#define _GNU_SOURCE
#pragma GCC target("amx-tile,xsave")
#include <cpuid.h>
#include <errno.h>
#include <immintrin.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static atomic_int lost, stop;

static void pin(long cpu) {
  cpu_set_t set;
  CPU_ZERO(&set);
  CPU_SET(cpu, &set);
  sched_setaffinity(0, sizeof set, &set);
}

static void *compete(void *cpu) {
  pin((long)cpu);
  while (!stop) sched_yield();
  return 0;
}

static void *first_use(void *cpu) {
  struct {
    uint8_t palette, row, reserved[14];
    uint16_t columns[16];
    uint8_t rows[16];
  } config = {.palette = 1, .columns = {64}, .rows = {16}};
  uint8_t in[1024], out[1024] = {0};
  pin((long)cpu);
  for (int i = 0; i < 1024; i++) in[i] = 1 + i % 251;
  _tile_loadconfig(&config);
  _tile_loadd(0, in, 64);
  nanosleep(&(struct timespec){0, 20000000}, 0);
  // Reading a tile that lost its shape would end the program.
  uint8_t shape[64];
  _tile_storeconfig(shape);
  if (!memcmp(shape, &config, 64)) _tile_stored(0, out, 64);
  if (memcmp(in, out, 1024)) lost++;
  _tile_release();
  return 0;
}

int main(void) {
  unsigned a, b, c, d, amx = 0, states = 0, enabled = 0;
  if (__get_cpuid_count(7, 0, &a, &b, &c, &d)) amx = (d >> 22 & 1) | (d >> 24 & 3);
  if (__get_cpuid_count(7, 1, &a, &b, &c, &d)) amx |= (a >> 21 & 1) | (d >> 8 & 1);
  if (__get_cpuid_count(0xd, 0, &a, &b, &c, &d)) states = a >> 17 & 3;
  if (__get_cpuid(1, &a, &b, &c, &d) && c & bit_OSXSAVE) enabled = _xgetbv(0) >> 17 & 3;
  uint64_t supported = 0;
  if (syscall(SYS_arch_prctl, 0x1021, &supported)) supported = 0;
  int denied = syscall(SYS_arch_prctl, 0x1023, 18) ? errno : 0;
  long cpus = sysconf(_SC_NPROCESSORS_ONLN);
  if (!denied) {
    pthread_t busy[64], user[64];
    for (long i = 0; i < cpus; i++) pthread_create(&busy[i], 0, compete, (void *)i);
    for (long i = 0; i < cpus; i++) pthread_create(&user[i], 0, first_use, (void *)i);
    for (long i = 0; i < cpus; i++) pthread_join(user[i], 0);
    stop = 1;
    for (long i = 0; i < cpus; i++) pthread_join(busy[i], 0);
  }
  printf("{\"cpuid\":%s,\"states\":%s,\"enabled\":%s,\"supported\":%s,\"denied\":%d,\"lost\":%d}\n",
         amx ? "true" : "false", states ? "true" : "false", enabled ? "true" : "false",
         supported >> 17 & 3 ? "true" : "false", denied, lost);
}
