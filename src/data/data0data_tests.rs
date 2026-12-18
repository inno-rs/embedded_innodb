#[cfg(test)]
mod tests {

    use crate::{
        data::data0types::DTuple,
        rem::rem0cmp::cmp_dtuple_rec,
        tests::test0utils::{FieldType, create_dtuples, create_records},
    };

    #[test]
    fn test_create_data_tuple() {
        let dtuples = create_dtuples(
            1,
            vec![
                FieldType::String(Some("heloo 1".to_string())),
                FieldType::String(Some("heloo 2".to_string())),
                FieldType::StringNullable,
            ],
        );

        let dtuple = dtuples.first().unwrap();

        assert_eq!(3, dtuple.n_fields);
        assert_eq!(3, dtuple.fields.len());

        let null_field = dtuple.dtuple_get_nth_field(2);
        assert!(null_field.dfield_is_null());
    }

    #[test]
    fn test_dtuple_get_data_size_int() {
        let dtuples = create_dtuples(1, vec![FieldType::Int(Some(5))]);
        let dtuple = dtuples.first().unwrap();

        assert_eq!(dtuple.dtuple_get_data_size(), 4);
        assert!(!dtuple.dtuple_get_nth_field(0).dfield_is_null());
    }

    #[test]
    fn test_dtuple_get_data_size_nullable_int() {
        let dtuples = create_dtuples(1, vec![FieldType::IntNullable(Some(5))]);
        let dtuple = dtuples.first().unwrap();

        assert_eq!(dtuple.dtuple_get_data_size(), 4);
        assert!(!dtuple.dtuple_get_nth_field(0).dfield_is_null());
    }

    #[test]
    fn test_dtuple_get_data_size_null_int() {
        let dtuples = create_dtuples(1, vec![FieldType::IntNullable(None)]);
        let dtuple = dtuples.first().unwrap();

        // A NULL of a fixed-size type takes its fixed size in the
        // REDUNDANT format (dtype_get_sql_null_size).
        assert_eq!(dtuple.dtuple_get_data_size(), 4);
        assert!(dtuple.dtuple_get_nth_field(0).dfield_is_null());
    }

    #[test]
    fn test_dtuple_get_data_size_string() {
        let dtuples = create_dtuples(
            1,
            vec![FieldType::String(Some("hello world!".to_string()))],
        );
        let dtuple = dtuples.first().unwrap();

        assert_eq!(dtuple.dtuple_get_data_size(), 12);
        assert!(!dtuple.dtuple_get_nth_field(0).dfield_is_null());
    }

    #[test]
    #[ignore]
    fn test_dtuple_get_data_size_nullable_string() {}

    /// Regression: dtuple_set_info_bits used to self-assign and drop the arg.
    #[test]
    fn test_dtuple_set_info_bits() {
        let mut dtuple =
            create_dtuples(1, vec![FieldType::String(Some("x".to_string()))])
                .remove(0);
        assert_eq!(dtuple.dtuple_get_info_bits(), 0);

        dtuple.dtuple_set_info_bits(0x20);
        assert_eq!(dtuple.dtuple_get_info_bits(), 0x20);
    }

    #[test]
    fn test_dtuple_get_data_size_null_string() {
        let dtuples = create_dtuples(1, vec![FieldType::StringNullable]);
        let dtuple = dtuples.first().unwrap();

        assert_eq!(dtuple.dtuple_get_data_size(), 0);
        assert!(dtuple.dtuple_get_nth_field(0).dfield_is_null());
    }

    #[test]
    fn test_dtuple_get_data_size_float() {
        let dtuples = create_dtuples(1, vec![FieldType::Float(Some(5.0))]);
        let dtuple = dtuples.first().unwrap();

        assert_eq!(dtuple.dtuple_get_data_size(), 4);
        assert!(!dtuple.dtuple_get_nth_field(0).dfield_is_null());
    }

    #[test]
    fn test_dtuple_get_data_size_nullable_float() {
        let dtuples =
            create_dtuples(1, vec![FieldType::FloatNullable(Some(5.0))]);
        let dtuple = dtuples.first().unwrap();

        assert_eq!(dtuple.dtuple_get_data_size(), 4);
        assert!(!dtuple.dtuple_get_nth_field(0).dfield_is_null());
    }

    #[test]
    fn test_dtuple_get_data_size_null_float() {
        let dtuples = create_dtuples(1, vec![FieldType::FloatNullable(None)]);
        let dtuple = dtuples.first().unwrap();

        // A NULL of a fixed-size type takes its fixed size in the
        // REDUNDANT format (dtype_get_sql_null_size).
        assert_eq!(dtuple.dtuple_get_data_size(), 4);
        assert!(dtuple.dtuple_get_nth_field(0).dfield_is_null());
    }

    #[test]
    fn test_dtuple_get_data_size_double() {
        let dtuples = create_dtuples(1, vec![FieldType::Double(Some(5.0))]);
        let dtuple = dtuples.first().unwrap();

        assert_eq!(dtuple.dtuple_get_data_size(), 8);
        assert!(!dtuple.dtuple_get_nth_field(0).dfield_is_null());
    }

    #[test]
    fn test_dtuple_get_data_size_nullable_double() {
        let dtuples =
            create_dtuples(1, vec![FieldType::DoubleNullable(Some(5.0))]);
        let dtuple = dtuples.first().unwrap();

        assert_eq!(dtuple.dtuple_get_data_size(), 8);
        assert!(!dtuple.dtuple_get_nth_field(0).dfield_is_null());
    }

    #[test]
    fn test_dtuple_get_data_size_null_double() {
        let dtuples = create_dtuples(1, vec![FieldType::DoubleNullable(None)]);
        let dtuple = dtuples.first().unwrap();

        // A NULL of a fixed-size type takes its fixed size in the
        // REDUNDANT format (dtype_get_sql_null_size).
        assert_eq!(dtuple.dtuple_get_data_size(), 8);
        assert!(dtuple.dtuple_get_nth_field(0).dfield_is_null());
    }

    #[test]
    fn test_dtuple_get_smallest() {
        let smallest = DTuple::dtuple_get_smallest(vec![]);

        let owning_page =
            create_records(1, vec![FieldType::Int(Some(i32::MIN))]);

        for off in owning_page.user_records() {
            let offsets = owning_page.offsets(off);
            assert_eq!(
                cmp_dtuple_rec(
                    owning_page.index.cmp,
                    &smallest,
                    &owning_page.frame,
                    off,
                    &offsets,
                ),
                -1
            );
        }
    }
}
