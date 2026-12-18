//! Positioned I/O keeps the reader independent of the writer's cursor.
use std::fs::File;
use std::io;

pub(super) fn read(file: &File, mut offset: u64, mut dst: &mut [u8]) -> io::Result<()> {
    while !dst.is_empty() {
        #[cfg(windows)]
        let result = std::os::windows::fs::FileExt::seek_read(file, dst, offset);
        #[cfg(unix)]
        let result = std::os::unix::fs::FileExt::read_at(file, dst, offset);
        #[cfg(not(any(windows, unix)))]
        let result: io::Result<usize> = Err(io::ErrorKind::Unsupported.into());
        let n = match result {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            value => value?,
        };
        offset += n as u64;
        dst = dst.get_mut(n..).ok_or(io::ErrorKind::InvalidData)?;
    }
    Ok(())
}

fn write(file: &File, mut offset: u64, mut src: &[u8]) -> io::Result<()> {
    while !src.is_empty() {
        #[cfg(windows)]
        let result = std::os::windows::fs::FileExt::seek_write(file, src, offset);
        #[cfg(unix)]
        let result = std::os::unix::fs::FileExt::write_at(file, src, offset);
        #[cfg(not(any(windows, unix)))]
        let result: io::Result<usize> = Err(io::ErrorKind::Unsupported.into());
        let n = match result {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            value => value?,
        };
        offset += n as u64;
        src = src.get(n..).ok_or(io::ErrorKind::InvalidData)?;
    }
    Ok(())
}

const BATCH: usize = 256 << 10;

pub(super) struct Writer<'a> {
    file: &'a File,
    offset: u64,
    pending: Vec<u8>,
}

impl<'a> Writer<'a> {
    pub fn new(file: &'a File) -> Self {
        Self::at(file, 0)
    }

    pub(super) fn at(file: &'a File, offset: u64) -> Self {
        Self {
            file,
            offset,
            pending: Vec::new(),
        }
    }

    pub fn append(&mut self, bytes: &[u8]) -> Option<()> {
        if self.pending.len() + bytes.len() > BATCH {
            self.publish()?;
        }
        if bytes.len() >= BATCH / 2 && self.pending.is_empty() {
            write(self.file, self.offset, bytes).ok()?;
            self.offset += bytes.len() as u64;
        } else {
            if self.pending.capacity() < BATCH {
                self.pending
                    .try_reserve_exact(BATCH - self.pending.len())
                    .ok()?;
            }
            self.pending.extend_from_slice(bytes);
        }
        Some(())
    }

    // Publish the index only after every byte of this stripe is readable.
    pub fn publish(&mut self) -> Option<()> {
        write(self.file, self.offset, &self.pending).ok()?;
        self.offset += self.pending.len() as u64;
        self.pending.clear();
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn published_ranges_are_independent_of_concurrent_appends() {
        let (_guard, file) = super::super::temporary().unwrap();
        let mut writer = Writer::new(&file);
        writer.append(&[7; 93]).unwrap();
        writer.append(&[11; 128]).unwrap();
        writer.publish().unwrap();
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut dst = [0; 128];
                read(&file, 93, &mut dst).unwrap();
                assert_eq!(dst, [11; 128]);
            });
            writer.append(&vec![19; BATCH]).unwrap();
            writer.publish().unwrap();
            reader.join().unwrap();
        });
        let mut end = [0; 8];
        read(&file, 221 + BATCH as u64 - 8, &mut end).unwrap();
        assert_eq!(end, [19; 8]);
    }
}
