/*
 * C shim of the innodb-capi C ABI: the three variadic functions of
 * Embedded InnoDB 1.0.6, which stable Rust cannot define.
 *
 * ib_cfg_set() reads its single variadic argument with the C type that
 * belongs to the variable (looked up with ib_cfg_var_get_type()) and hands
 * it to the non-variadic Rust function innodb_capi_cfg_set(). The SQL
 * entry points ignore their arguments: the internal SQL parser is not
 * ported, so they always report DB_UNSUPPORTED (after the same checks the
 * Rust side does).
 *
 * The public names (ib_cfg_set, ib_exec_sql, ib_exec_ddl_sql) are Rust
 * naked functions that tail-jump here (capi/abi/src/variadic.rs): a Rust
 * cdylib exports only symbols defined in Rust, so the C functions below
 * carry internal names. The jump leaves registers and stack untouched, so
 * the variadic arguments arrive exactly as the caller passed them.
 *
 * Keep this file minimal: every decision is made in Rust.
 */

#include <stdarg.h>
#include <stddef.h>

#include "innodb.h"

/* Implemented in Rust (capi/abi/src/cfg.rs and misc.rs). Not public API. */
ib_err_t innodb_capi_cfg_set(const char* name, ib_cfg_type_t type,
			     unsigned long num, const char* text, ib_cb_t cb);
ib_err_t innodb_capi_exec_sql(const char* sql, ib_ulint_t n_args, int ddl);

ib_err_t innodb_capi_shim_cfg_set(const char* name, ...);
ib_err_t innodb_capi_shim_exec_sql(const char* sql, ib_ulint_t n_args, ...);
ib_err_t innodb_capi_shim_exec_ddl_sql(const char* sql, ib_ulint_t n_args,
				       ...);

/* ib_cfg_set() */
ib_err_t
innodb_capi_shim_cfg_set(const char* name, ...)
{
	ib_cfg_type_t	type;
	ib_err_t	err;
	va_list		ap;

	if (name == NULL) {
		return(DB_INVALID_INPUT);
	}

	err = ib_cfg_var_get_type(name, &type);
	if (err != DB_SUCCESS) {
		return(err);
	}

	va_start(ap, name);
	switch (type) {
	case IB_CFG_IBOOL:
		err = innodb_capi_cfg_set(
			name, type, va_arg(ap, ib_bool_t), NULL, NULL);
		break;
	case IB_CFG_ULINT:
		err = innodb_capi_cfg_set(
			name, type, va_arg(ap, ib_ulint_t), NULL, NULL);
		break;
	case IB_CFG_ULONG:
		err = innodb_capi_cfg_set(
			name, type, va_arg(ap, unsigned long), NULL, NULL);
		break;
	case IB_CFG_TEXT:
		err = innodb_capi_cfg_set(
			name, type, 0, va_arg(ap, const char*), NULL);
		break;
	case IB_CFG_CB:
		err = innodb_capi_cfg_set(
			name, type, 0, NULL, va_arg(ap, ib_cb_t));
		break;
	default:
		err = DB_ERROR;
		break;
	}
	va_end(ap);

	return(err);
}

/* ib_exec_sql() */
ib_err_t
innodb_capi_shim_exec_sql(const char* sql, ib_ulint_t n_args, ...)
{
	return(innodb_capi_exec_sql(sql, n_args, 0));
}

/* ib_exec_ddl_sql() */
ib_err_t
innodb_capi_shim_exec_ddl_sql(const char* sql, ib_ulint_t n_args, ...)
{
	return(innodb_capi_exec_sql(sql, n_args, 1));
}
