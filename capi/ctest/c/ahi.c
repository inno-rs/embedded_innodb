/* 1.0.6 without its adaptive hash index, for the measurements: it is off if
C106_NO_AHI is set. The option --ib-disable-ahi of the original programs
leaves it on: it sets `adaptive_hash_index` to false, and the library takes
the setting the wrong way round. */
#include <stdlib.h>

extern char btr_search_enabled;

__attribute__((constructor)) static void ahi_init(void)
{
	if (getenv("C106_NO_AHI")) btr_search_enabled = 0;
}
