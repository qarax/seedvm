/* A lost update, for seedvm gdb (README, scripts/workloads.sh).
 *
 *     cc -g -O1 -static -pthread -o race examples/race.c
 *
 * Two threads add to one total without a lock, each turn reading it, working
 * a little and writing it back. If one is preempted in between, what the other
 * added meanwhile is lost, and the program aborts.
 */
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>

enum { TURNS = 100000 };

static long total;
static long done[2];

/* What a thread does between reading the total and writing it. */
static __attribute__((noinline)) long work(long seen, int turn)
{
	for (volatile int i = 0; i < turn % 100; i++)
		;
	return seen + 1;
}

static void *add(void *which)
{
	for (int turn = 0; turn < TURNS; turn++) {
		long seen = total;
		total = work(seen, turn);
		done[(long)which]++;
	}
	return NULL;
}

int main(void)
{
	pthread_t threads[2];

	for (long i = 0; i < 2; i++)
		pthread_create(&threads[i], NULL, add, (void *)i);
	for (int i = 0; i < 2; i++)
		pthread_join(threads[i], NULL);
	printf("%ld of %ld additions\n", total, done[0] + done[1]);
	if (total != done[0] + done[1])
		abort();
	return 0;
}
