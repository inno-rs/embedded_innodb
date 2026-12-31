/* What a test wants to know about the locks of 1.0.6: who waits, and what is
locked. The C API doesn't tell, and the monitor only prints the first ten locks
of a transaction. This file is not part of the original. */

#define LOCK_MODULE_IMPLEMENTATION

#include "univ.i"
#include "buf0buf.h"
#include "dict0dict.h"
#include "lock0lock.h"
#include "lock0priv.h"
#include "mtr0mtr.h"
#include "page0page.h"
#include "rem0rec.h"
#include "srv0srv.h"
#include "trx0trx.h"

/* Whether all of these transactions wait for a lock at this moment. */
int
innodb_oracle_all_wait(
	trx_t* const*	trxs,
	ulint		n)
{
	ulint	i;
	int	all	= TRUE;

	mutex_enter(&kernel_mutex);

	for (i = 0; i < n; i++) {
		all = all && trxs[i]->que_state == TRX_QUE_LOCK_WAIT;
	}

	mutex_exit(&kernel_mutex);

	return(all);
}

/* Is told of a table lock (index is NULL), or of one record in a record lock.
key is the deletion mark of the record and the fields that make it unique, each
after its length in one byte (255 for NULL). It is empty for the supremum, and
NULL if no record has this heap number. */
typedef void (*lock_line_t)(
	void*		arg,
	const void*	lock,
	const char*	table,
	const char*	index,
	ulint		type_mode,
	ulint		heap_no,
	const byte*	key,
	ulint		key_len);

static
ulint
copy_key(
	const lock_t*	lock,
	const rec_t*	rec,
	byte*		key)
{
	mem_heap_t*	heap	= NULL;
	ulint		n	= dict_index_get_n_unique_in_tree(lock->index);
	ulint*		offsets	= rec_get_offsets(rec, lock->index, NULL, n,
						  &heap);
	ulint		size	= 0;
	ulint		i;

	key[size++] = rec_get_deleted_flag(rec, rec_offs_comp(offsets)) != 0;

	for (i = 0; i < n; i++) {
		ulint		len;
		const byte*	field = rec_get_nth_field(rec, offsets, i,
							  &len);

		if (len == UNIV_SQL_NULL) {
			key[size++] = 255;
		} else {
			ut_a(len < 100 && size + len < 500);
			key[size++] = (byte) len;
			memcpy(key + size, field, len);
			size += len;
		}
	}

	mem_heap_free(heap);

	return(size);
}

/* Lists the locks of a transaction. Returns FALSE if a page was latched or
not in the pool; the list isn't complete then. */
int
innodb_oracle_locks(
	const trx_t*	trx,
	lock_line_t	line,
	void*		arg)
{
	const lock_t*	lock;
	int		complete = TRUE;

	mutex_enter(&kernel_mutex);

	for (lock = UT_LIST_GET_FIRST(trx->trx_locks);
	     lock != NULL && complete;
	     lock = UT_LIST_GET_NEXT(trx_locks, lock)) {

		const buf_block_t*	block;
		mtr_t			mtr;
		ulint			i;

		if (lock_get_type_low(lock) == LOCK_TABLE) {
			line(arg, lock, lock->un_member.tab_lock.table->name,
			     NULL, lock->type_mode, 0, NULL, 0);
			continue;
		}

		mtr_start(&mtr);

		block = buf_page_try_get(lock->un_member.rec_lock.space,
					 lock->un_member.rec_lock.page_no,
					 &mtr);
		complete = block != NULL;

		for (i = 0; complete && i < lock->un_member.rec_lock.n_bits;
		     i++) {
			const rec_t*	rec;
			byte		key[500];
			ulint		size = 0;

			/* lock_rec_get_nth_bit(), which is static. */
			if (!(((const byte*) &lock[1])[i / 8]
			      >> (i % 8) & 1)) {
				continue;
			}

			rec = page_find_rec_with_heap_no(
				buf_block_get_frame(block), i);

			if (rec != NULL && page_rec_is_user_rec(rec)) {
				size = copy_key(lock, rec, key);
			}

			line(arg, lock, lock->index->table_name,
			     lock->index->name, lock->type_mode, i,
			     rec ? key : NULL, size);
		}

		mtr_commit(&mtr);
	}

	mutex_exit(&kernel_mutex);

	return(complete);
}
