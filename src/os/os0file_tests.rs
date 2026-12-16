#[cfg(test)]
mod tests {
    use crate::{
        innodb::innodb0types::{IB_FILE_BLOCK_SIZE, UNIV_PAGE_SIZE},
        os::os0file::{
            CreateMode, WriteResult, os_file_create, os_file_delete,
            os_file_fsync, os_file_get_size, os_file_read, os_file_set_size,
            os_file_write,
        },
    };

    /// Returns a path for `name` inside a fresh per-test temp directory.
    /// Keep the returned `TempDir` alive while the file is in use.
    fn temp_file(name: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let path = dir.path().join(name).to_str().unwrap().to_string();
        (dir, path)
    }

    #[test]
    fn test_os_file_write() {
        // Create a test file
        let (_dir, file_name) = temp_file("test_file.txt");
        let file_name = file_name.as_str();
        let file_creation_result =
            os_file_create(file_name, CreateMode::OsFileOpen);
        assert!(file_creation_result.is_some());

        let mut os_file = file_creation_result.unwrap();

        let mut data = b"Hello, world!".to_vec();
        data.resize(IB_FILE_BLOCK_SIZE, 0);
        let offset = 0;
        let len = data.len();

        // Write data to the file
        let result: Result<WriteResult, String> =
            os_file_write(&mut os_file, data.as_slice(), offset, len);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), WriteResult {});

        // Read the file to verify the write.
        let mut read_buffer = vec![0; IB_FILE_BLOCK_SIZE];
        let read_result = os_file_read(
            &mut os_file,
            offset,
            len,
            read_buffer.as_mut_slice(),
        );
        if let Err(e) = read_result {
            panic!("Failed to read file after write: {}", e);
        }
        assert!(read_result.is_ok());

        assert_eq!(read_buffer, data);

        os_file_delete(file_name).expect("should remove file");
    }

    #[test]
    fn test_os_file_get_size() {
        // Create a test file
        let (_dir, file_name) = temp_file("test.txt");
        let file_name = file_name.as_str();
        let file_creation_result =
            os_file_create(file_name, CreateMode::OsFileOpen);
        assert!(file_creation_result.is_some());

        let mut os_file = file_creation_result.unwrap();

        let mut data = b"Hello, world!".to_vec();
        data.resize(IB_FILE_BLOCK_SIZE, 0);
        let offset = 0;
        let len = data.len();

        // Write data to the file
        let result: Result<WriteResult, String> =
            os_file_write(&mut os_file, data.as_slice(), offset, len);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), WriteResult {});

        os_file_fsync(&os_file).unwrap();

        // Get the size of the file
        let size = os_file_get_size(&os_file);
        assert!(size >= 0, "File size should be non-negative");
        assert_eq!(
            size as usize,
            data.len(),
            "File size should match written data length"
        );

        os_file_delete(file_name).expect("should remove file");
    }

    #[test]
    fn test_os_file_set_size() {
        let (_dir, file_name) = temp_file("test_set_size");
        let file_creation_result =
            os_file_create(&file_name, CreateMode::OsFileOpen);
        assert!(file_creation_result.is_some());

        let mut os_file = file_creation_result.unwrap();

        assert_eq!(os_file_get_size(&os_file), 0);

        let new_size = (UNIV_PAGE_SIZE * 10) as i64;

        let result = os_file_set_size(&mut os_file, new_size as u64);
        assert!(result.is_ok());
        assert_eq!(
            os_file_get_size(&os_file),
            new_size,
            "File size should match set size"
        );

        os_file_delete(&file_name).expect("should remove file");
    }

    #[test]
    fn test_os_file_fsync() {
        let (_dir, file_name) = temp_file("test_file_fsync.txt");
        let file_name = file_name.as_str();
        let file_creation_result =
            os_file_create(file_name, CreateMode::OsFileOpen);

        let mut os_file = file_creation_result.unwrap();

        // Write data to the file
        let mut data = b"Data to be synced.".to_vec();
        data.resize(IB_FILE_BLOCK_SIZE, 0);
        let offset = 0;
        let len = data.len();
        os_file_write(&mut os_file, data.as_slice(), offset, len)
            .expect("write should succeed");

        let result = os_file_fsync(&os_file);
        assert!(result.is_ok());

        os_file_delete(file_name).expect("should remove file");
    }
}
