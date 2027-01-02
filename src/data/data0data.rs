use std::fmt;

use tracing::error;

use crate::{
    data::data0types::{
        DATA_CHAR, DATA_CLIENT, DATA_INT, DATA_NOT_NULL, DATA_VARCHAR, DField,
        DFieldBuilder, DTYPE_VARCHAR, DTuple, DTupleBuilder, DType,
        UNIV_SMALLEST_REC_DATA,
    },
    innodb::innodb0types::UNIV_SQL_NULL,
    rem::rem0rec::{
        REC_INFO_MIN_REC_FLAG, dtuple_get_data_size_old,
        rec_get_converted_extra_size,
    },
    ut::ut0dbg::{ut_a, ut_ad},
    ut_panic,
};

/// Implements the Display trait for DTuple.
/// This allows DTuple instances to be formatted as strings using the `{}` format specifier.
/// The formatted output includes the number of fields and the string representation of each field.
/// ```
impl fmt::Display for DTuple {
    /// Formats the DTuple for display.
    ///
    /// # Arguments
    ///
    /// * `f` - A mutable reference to the formatter.
    ///
    /// # Returns
    ///
    /// * A Result indicating whether the formatting was successful.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n_fields = self.dtuple_get_n_fields();

        write!(f, "DATA TUPLE: n_fields {}; ", n_fields)?;

        for i in 0..n_fields {
            write!(f, "{} ", i)?;

            let dfield = self.dtuple_get_nth_field(i);

            write!(f, "{} ", dfield)?;

            write!(f, "; ")?;
        }

        Ok(())
    }
}

/// Implements the Display trait for DField.
/// This allows DField instances to be formatted as strings using the `{}` format specifier.
/// The formatted output depends on the field's type and content:
/// - NULL fields are displayed as "NULL"
/// - Character and varchar fields are displayed as their string representation
/// - Integer fields are displayed as their raw byte representation
/// - External fields have "external" appended to their representation
/// ```
impl fmt::Display for DField {
    /// Formats the DField for display.
    ///
    /// # Arguments
    ///
    /// * `f` - A mutable reference to the formatter.
    ///
    /// # Returns
    ///
    /// * A Result indicating whether the formatting was successful.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.dfield_is_null() {
            return write!(f, "NULL");
        }

        let data = self.dfield_get_data();

        match self.dfield_get_type().m_type as usize {
            n if n == DATA_CHAR || n == DATA_VARCHAR => {
                write!(f, "{:?}", std::str::from_utf8(data).unwrap())?;

                if self.dfield_is_ext() {
                    write!(f, "external")?;
                }
            }
            n if n == DATA_INT => {
                ut_a!(data.len() == 4);
                write!(f, "{:?}", data)?;
            }
            _ => {}
        }

        Ok(())
    }
}

impl DTuple {
    /// Creates a new tuple with the specified number of fields.
    ///
    /// # Arguments
    ///
    /// * `number_of_fields` - The number of fields to allocate in the tuple.
    ///
    /// # Returns
    ///
    /// * A new DTuple instance with the specified number of fields.
    pub fn new(number_of_fields: usize) -> Self {
        let d_fields = vec![DField::new(vec![]); number_of_fields];
        DTuple {
            n_fields: number_of_fields,
            info_bits: 0,
            fields: d_fields,
            n_fields_cmp: number_of_fields,
        }
    }

    /// The memory of the values.
    pub(crate) fn room(&self) -> usize {
        self.fields.iter().map(|f| f.data.capacity()).sum()
    }

    /// Whether a cursor makes its next key in the memory of this one. That of a
    /// longer key is freed.
    pub(crate) fn is_worth_keeping(&self) -> bool {
        self.room() <= 256
    }

    /// Sets the info bits of the tuple.
    ///
    /// # Arguments
    ///
    /// * `info_bits` - The info bits to set.
    ///
    /// # Returns
    ///
    /// * `None` if the operation was successful, or an error if it failed.
    pub fn dtuple_set_info_bits(&mut self, info_bits: usize) {
        self.info_bits = info_bits;
    }

    /// Sets the info n_fields_cmp of the tuple.
    ///
    /// # Arguments
    ///
    /// * `n_fields_cmp` - The number of fields to use during comparison.
    ///
    /// # Returns
    ///
    /// * `None` if the operation was successful, or an error if it failed.
    pub fn dtuple_set_n_fields_cmp(&mut self, n_fields_cmp: usize) {
        self.n_fields_cmp = n_fields_cmp;
    }

    /// Gets the info bits of the tuple.
    ///
    /// # Returns
    ///
    /// * The info bits of the tuple.
    pub fn dtuple_get_info_bits(&self) -> usize {
        self.info_bits
    }

    /// Retrieve the nth field from the tuple.
    ///
    /// # Arguments
    ///
    /// * `n` - The index of the field to retrieve.
    ///
    /// # Returns
    ///
    /// * The nth field of the tuple.
    pub fn dtuple_get_nth_field_mut(&mut self, n: usize) -> &mut DField {
        if n < self.n_fields {
            self.fields.get_mut(n).unwrap()
        } else {
            ut_panic!("Field number out of range");
        }
    }

    /// Retrieve the nth field from the tuple (immutable reference).
    ///
    /// # Arguments
    ///
    /// * `n` - The index of the field to retrieve.
    ///
    /// # Returns
    ///
    /// * The nth field of the tuple.
    ///
    /// # Panics
    ///
    /// * If the field number is out of range.
    pub fn dtuple_get_nth_field(&self, n: usize) -> &DField {
        if n < self.n_fields {
            self.fields.get(n).unwrap()
        } else {
            ut_panic!("Field number out of range");
        }
    }

    /// Gets the number of fields in the tuple.
    ///
    /// # Returns
    ///
    /// * The number of fields in the tuple.
    ///
    pub fn dtuple_get_n_fields(&self) -> usize {
        self.n_fields
    }

    /// Gets the number of fields in the tuple to be used for comparison.
    ///
    /// # Returns
    ///
    /// * The number of fields in the tuple.
    ///
    pub fn dtuple_get_n_fields_cmp(&self) -> usize {
        self.n_fields_cmp
    }

    /// Return the sum of data lengths of a tuple.
    /// The space occupied by tuple struct or field structs is not counted.
    ///
    /// # Returns
    ///
    /// * The sum of data lengths of the tuple.
    pub fn dtuple_get_data_size(&self) -> usize {
        dtuple_get_data_size_old(&self.fields[..self.n_fields])
    }

    /// Return the size of data tuple when converted to physical record.
    ///
    /// # Arguments
    ///
    /// `n_ext`: Number of external fields.
    ///
    /// # Returns
    ///
    /// Size
    pub fn rec_get_converted_size(&self, n_ext: usize) -> usize {
        let data_size = self.dtuple_get_data_size();
        let extra_size = rec_get_converted_extra_size(
            data_size,
            self.dtuple_get_n_fields(),
            n_ext,
        );

        data_size + extra_size
    }

    pub fn dtuple_validate(&self) -> bool {
        ut_a!(self.dtuple_type_checked());
        true
    }

    /// Checks if the dtuple is typed.
    ///
    /// # Returns
    ///
    /// True, if all the fields are type checked.
    /// False, otherwise.
    pub fn dtuple_type_checked(&self) -> bool {
        let n_fields = self.dtuple_get_n_fields();
        for index in 0..n_fields {
            let field = self.dtuple_get_nth_field(index);

            ut_a!(field.dfield_check_typed());
        }

        true
    }

    /// Creates a DTuple representing the smallest record in the universe.
    /// Any record created by the user should be larger than this.
    ///
    /// # Returns
    ///
    /// * A DTuple instance representing the smallest record.
    pub fn dtuple_get_smallest(fields: Vec<DField>) -> DTuple {
        let data = UNIV_SMALLEST_REC_DATA.bytes().collect::<Vec<u8>>();
        let len = data.len();
        let mut typ = DTYPE_VARCHAR.clone();
        typ.pr_type |= DATA_NOT_NULL;

        let fields_len = fields.len() + 1 /* One for UNIV_SMALLEST_REC_DATA*/;

        let dfield = DFieldBuilder::default()
            .data(data)
            .len(len)
            .dtype(typ)
            .build()
            .unwrap();

        DTupleBuilder::default()
            .fields(
                std::iter::once(dfield).chain(fields).collect::<Vec<DField>>(),
            )
            .n_fields(fields_len)
            .info_bits(REC_INFO_MIN_REC_FLAG as usize)
            .n_fields_cmp(1)
            .build()
            .unwrap()
    }
}

impl DField {
    /// Creates a new data field with the specified data pointer.
    ///
    /// # Arguments
    ///
    /// * `data_ptr` - Pointer to the data for this field.
    ///
    /// # Returns
    ///
    /// * A new DField instance with the specified data pointer.
    pub fn new(data: Vec<u8>) -> Self {
        DField {
            data,
            len: 0,
            ext: false,
            dtype: DType {
                m_type: 0,
                len: 0,
                pr_type: 0,
                mb_min_len: 0,
                mb_max_len: 0,
            },
        }
    }

    pub fn dfield_set_null(&mut self) {
        self.dfield_set_data(vec![], UNIV_SQL_NULL);
    }

    /// Set the data of the field.
    ///
    /// # Arguments
    ///
    /// * `data` - pointer to the data.
    /// * `len` - length of the data.
    ///
    pub fn dfield_set_data(&mut self, data: Vec<u8>, len: usize) {
        ut_ad!((data.is_empty() && len == UNIV_SQL_NULL) || data.len() == len);

        self.data = data;
        self.len = len;
    }

    /// Get the pointer to the data field.
    ///
    /// # Returns
    ///
    /// * Pointer to the data field.
    pub fn dfield_get_data(&self) -> &Vec<u8> {
        self.data.as_ref()
    }

    /// Set the type of the field.
    ///
    /// # Arguments
    ///
    /// * `m_type` - main data type.
    /// * `pr_type` - precision type.
    /// * `len` - precision of type.
    ///
    pub fn set_type(&mut self, m_type: usize, pr_type: usize, len: usize) {
        self.dtype.m_type = m_type as u16;
        self.dtype.pr_type = pr_type;
        self.dtype.len = len as u16;
    }

    /// Get length of field data.
    ///
    /// # Returns
    ///
    /// * The length of the field data.
    pub fn dfield_get_len(&self) -> usize {
        self.len
    }

    /// Gets the data type of the field.
    ///
    /// # Returns
    ///
    /// * A clone of the field's data type.
    pub fn dfield_get_type(&self) -> DType {
        self.dtype.clone()
    }

    /// Determines if the field is an SQL nullptr.
    ///
    /// # Returns
    ///
    /// * `true` if the field is NULL, `false` otherwise.
    pub fn dfield_is_null(&self) -> bool {
        self.len == UNIV_SQL_NULL
    }

    /// Determines if the field is stored externally.
    ///
    /// # Returns
    ///
    /// * `true` if the field is stored externally, `false` otherwise.
    pub fn dfield_is_ext(&self) -> bool {
        self.ext
    }

    /// Checks if the data in the tuple is typed.
    pub fn dfield_check_typed(&self) -> bool {
        let dtype = self.dfield_get_type();
        if dtype.m_type > DATA_CLIENT as u16
            || dtype.m_type < DATA_VARCHAR as u16
        {
            error!(
                "Error: data type field {}, len {}",
                dtype.m_type, dtype.len
            );

            ut_ad!(false);
            return false;
        }

        true
    }

    /// Compares two data fields for binary equality.
    ///
    /// # Arguments
    ///
    /// * `field1` - The first field to compare.
    /// * `field2` - The second field to compare.
    ///
    /// # Returns
    ///
    /// * `true` if the fields have identical data, `false` otherwise.
    pub fn dfield_data_are_binary_equal(
        field1: &DField,
        field2: &DField,
    ) -> bool {
        let len = field1.dfield_get_len();
        len == field2.dfield_get_len()
            && (field1.dfield_get_len() == UNIV_SQL_NULL
                || field1.dfield_get_data().eq(field2.dfield_get_data()))
    }
}

impl DType {
    /// Gets the size of an SQL NULL value for this data type.
    ///
    /// # Returns
    ///
    /// * The size of an SQL NULL value for this data type.
    pub fn dtype_get_sql_null_size(&self) -> usize {
        crate::rem::rem0types::dtype_get_fixed_size_low(
            self.m_type,
            self.pr_type as u32,
            self.len as usize,
            self.mb_min_len,
            self.mb_max_len,
            false,
        )
    }
}
