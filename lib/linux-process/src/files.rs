//! Флаги `openat`, начало отсчёта `lseek`, узлы устройств и `struct stat` AArch64.

use filesystem_abi::AccessMode;
use posix::{Creation, Errno, OpenOptions, Whence};
use syscall::PAGE_SIZE;

use crate::abi::put;

const AT_FDCWD: i32 = -100;

/// Флаг `newfstatat`, с которым пустой путь называет сам `dirfd`.
pub const AT_EMPTY_PATH: u64 = 0x1000;

/// Флаг `newfstatat`, который вызов принимает без действия.
pub const AT_SYMLINK_NOFOLLOW: u64 = 0x100;

const O_ACCMODE: u64 = 0o3;
const O_RDONLY: u64 = 0o0;
const O_WRONLY: u64 = 0o1;
const O_RDWR: u64 = 0o2;
const O_CREAT: u64 = 0o100;
const O_EXCL: u64 = 0o200;
const O_NOCTTY: u64 = 0o400;
const O_TRUNC: u64 = 0o1000;
const O_APPEND: u64 = 0o2000;
const O_NONBLOCK: u64 = 0o4000;
const O_DIRECTORY: u64 = 0o40000;
const O_LARGEFILE: u64 = 0o400_000;
/// Флаг `openat` и `dup3`: дескриптор закрывается при `execve`.
pub const O_CLOEXEC: u64 = 0o2_000_000;

const O_IGNORED: u64 = O_NOCTTY | O_NONBLOCK | O_LARGEFILE;
const O_KNOWN: u64 =
    O_ACCMODE | O_CREAT | O_EXCL | O_TRUNC | O_APPEND | O_DIRECTORY | O_CLOEXEC | O_IGNORED;

/// Флаг `unlinkat`: имя называет каталог.
pub const AT_REMOVEDIR: u64 = 0x200;

/// Команда `fcntl`: копия под наименьший свободный номер не меньше аргумента.
pub const F_DUPFD: u64 = 0;

/// Команда `fcntl`: чтение флагов дескриптора.
pub const F_GETFD: u64 = 1;

/// Команда `fcntl`: запись флагов дескриптора.
pub const F_SETFD: u64 = 2;

/// Команда `fcntl`: `F_DUPFD` с флагом `FD_CLOEXEC` у копии.
pub const F_DUPFD_CLOEXEC: u64 = 1030;

/// Команда `fcntl`: чтение состояния описания, режима доступа и `O_APPEND`.
pub const F_GETFL: u64 = 3;

/// Флаг дескриптора: закрыть при `execve`.
pub const FD_CLOEXEC: u64 = 1;

const SEEK_SET: u64 = 0;
const SEEK_CUR: u64 = 1;
const SEEK_END: u64 = 2;

const DT_REG: u8 = 8;
const DT_DIR: u8 = 4;

const S_IFCHR: u32 = 0o020_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;

const FILE_PERMISSIONS: u32 = 0o644;
const DIRECTORY_PERMISSIONS: u32 = 0o755;
const DEVICE_PERMISSIONS: u32 = 0o666;

const DIRENT_INO: usize = 0;
const DIRENT_OFF: usize = 8;
const DIRENT_RECLEN: usize = 16;
const DIRENT_TYPE: usize = 18;
const DIRENT_NAME: usize = 19;
const DIRENT_ALIGN: usize = 8;

const ST_DEV: usize = 0;
const ST_INO: usize = 8;
const ST_MODE: usize = 16;
const ST_NLINK: usize = 20;
const ST_RDEV: usize = 32;
const ST_SIZE: usize = 48;
const ST_BLKSIZE: usize = 56;

/// Разобранные флаги `openat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Opening {
    pub options: OpenOptions,
    /// Путь обязан называть каталог (`O_DIRECTORY`).
    pub directory: bool,
    /// Дескриптор закрывается при `execve` (`O_CLOEXEC`).
    pub close_on_exec: bool,
}

/// Вид узла записи каталога для `d_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirentKind {
    /// `DT_REG`.
    File,
    /// `DT_DIR`.
    Directory,
}

/// Запись `linux_dirent64`, которую `getdents64` кладёт в буфер гостя.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dirent<'a> {
    pub inode: u64,
    /// Позиция каталога после этой записи.
    pub offset: u64,
    pub kind: DirentKind,
    pub name: &'a [u8],
}

/// Узел устройства, который исполняет обработчик.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Device {
    /// `/dev/null`.
    Null,
    /// `/dev/zero`.
    Zero,
    /// `/dev/urandom`.
    Random,
}

/// Вид узла для `st_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeClass {
    File,
    Directory,
    /// Символьный узел с номером устройства `device` в кодировке `makedev`.
    Character {
        device: u64,
    },
}

/// `struct stat` AArch64. Времена, владельцы и `st_blocks` нулевые.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    class: NodeClass,
    size: u64,
    volume: u64,
    node: u64,
}

impl Device {
    /// Узел по пути гостя.
    pub fn of_path(path: &[u8]) -> Option<Self> {
        match path {
            b"/dev/null" => Some(Self::Null),
            b"/dev/zero" => Some(Self::Zero),
            b"/dev/urandom" => Some(Self::Random),
            _ => None,
        }
    }

    /// Номер устройства Linux в кодировке `makedev` со старшим номером 1.
    pub const fn number(self) -> u64 {
        const MEMORY_MAJOR: u64 = 1 << 8;

        match self {
            Self::Null => MEMORY_MAJOR | 3,
            Self::Zero => MEMORY_MAJOR | 5,
            Self::Random => MEMORY_MAJOR | 9,
        }
    }
}

impl Stat {
    /// Размер структуры в памяти гостя.
    pub const BYTES: usize = 128;

    /// Метаданные узла `node` тома `volume`. Размер символьного узла не учитывается.
    pub const fn new(class: NodeClass, size: u64, volume: u64, node: u64) -> Self {
        Self {
            class,
            size,
            volume,
            node,
        }
    }

    /// Байты структуры в раскладке AArch64.
    pub fn to_bytes(&self) -> [u8; Self::BYTES] {
        let (mode, device, size) = match self.class {
            NodeClass::File => (S_IFREG | FILE_PERMISSIONS, 0, self.size),
            NodeClass::Directory => (S_IFDIR | DIRECTORY_PERMISSIONS, 0, self.size),
            NodeClass::Character { device } => (S_IFCHR | DEVICE_PERMISSIONS, device, 0),
        };
        let size = i64::try_from(size).unwrap_or(i64::MAX);
        let block = u32::try_from(PAGE_SIZE).unwrap_or(u32::MAX);

        let mut bytes = [0; Self::BYTES];
        put(&mut bytes, ST_DEV, &self.volume.to_le_bytes());
        put(&mut bytes, ST_INO, &self.node.to_le_bytes());
        put(&mut bytes, ST_MODE, &mode.to_le_bytes());
        put(&mut bytes, ST_NLINK, &1_u32.to_le_bytes());
        put(&mut bytes, ST_RDEV, &device.to_le_bytes());
        put(&mut bytes, ST_SIZE, &size.to_le_bytes());
        put(&mut bytes, ST_BLKSIZE, &block.to_le_bytes());

        bytes
    }
}

impl Dirent<'_> {
    const fn record_len(&self) -> usize {
        (DIRENT_NAME + self.name.len() + 1).next_multiple_of(DIRENT_ALIGN)
    }

    /// Пишет запись в начало `target` и возвращает её длину. `None` означает, что запись не
    /// помещается, а `target` остаётся прежним.
    pub fn write(&self, target: &mut [u8]) -> Option<usize> {
        let length = self.record_len();
        let record = target.get_mut(..length)?;
        let reclen = u16::try_from(length).ok()?;
        let kind = match self.kind {
            DirentKind::File => DT_REG,
            DirentKind::Directory => DT_DIR,
        };

        record.fill(0);
        put(record, DIRENT_INO, &self.inode.to_le_bytes());
        put(record, DIRENT_OFF, &self.offset.to_le_bytes());
        put(record, DIRENT_RECLEN, &reclen.to_le_bytes());
        put(record, DIRENT_TYPE, &[kind]);
        put(record, DIRENT_NAME, self.name);

        Some(length)
    }
}

/// Флаги `openat` из младших 32 бит регистра. Неизвестный бит, режим доступа 3 и `O_CREAT`
/// вместе с `O_DIRECTORY` дают `InvalidArgument`.
pub fn open_options(flags: u64) -> Result<Opening, Errno> {
    let flags = flags & u64::from(u32::MAX);
    if flags & !O_KNOWN != 0 {
        return Err(Errno::InvalidArgument);
    }

    let set = |flag: u64| flags & flag != 0;
    if set(O_CREAT) && set(O_DIRECTORY) {
        return Err(Errno::InvalidArgument);
    }

    Ok(Opening {
        options: OpenOptions {
            access: access(flags)?,
            creation: Creation::of(set(O_CREAT), set(O_EXCL)),
            truncate: set(O_TRUNC),
            append: set(O_APPEND),
        },
        directory: set(O_DIRECTORY),
        close_on_exec: set(O_CLOEXEC),
    })
}

/// Начало отсчёта `lseek`.
pub fn whence(value: u64) -> Result<Whence, Errno> {
    match value & u64::from(u32::MAX) {
        SEEK_SET => Ok(Whence::Start),
        SEEK_CUR => Ok(Whence::Current),
        SEEK_END => Ok(Whence::End),
        _ => Err(Errno::InvalidArgument),
    }
}

/// Значение `F_GETFL`: режим доступа `access` и `O_APPEND`, если описание дописывает в конец.
/// Остальные флаги `openat` либо действуют только при открытии (`O_CREAT`, `O_EXCL`, `O_TRUNC`,
/// `O_DIRECTORY`), либо принимаются без действия (`O_NOCTTY`, `O_NONBLOCK`, `O_LARGEFILE`) и
/// не хранятся.
pub const fn status_flags(access: AccessMode, append: bool) -> u64 {
    let access = match access {
        AccessMode::Read => O_RDONLY,
        AccessMode::Write => O_WRONLY,
        AccessMode::ReadWrite => O_RDWR,
    };

    if append { access | O_APPEND } else { access }
}

/// Флаги `dup3` из младших 32 бит регистра. `true` означает копию с `FD_CLOEXEC`. Флаг, кроме
/// `O_CLOEXEC`, даёт `InvalidArgument`.
pub fn dup3_close_on_exec(flags: u64) -> Result<bool, Errno> {
    match flags & u64::from(u32::MAX) {
        0 => Ok(false),
        O_CLOEXEC => Ok(true),
        _ => Err(Errno::InvalidArgument),
    }
}

/// `dirfd` из младших 32 бит регистра называет текущий каталог.
pub fn is_current_directory(dirfd: u64) -> bool {
    dirfd & u64::from(u32::MAX) == u64::from(AT_FDCWD.cast_unsigned())
}

fn access(flags: u64) -> Result<AccessMode, Errno> {
    match flags & O_ACCMODE {
        O_RDONLY => Ok(AccessMode::Read),
        O_WRONLY => Ok(AccessMode::Write),
        O_RDWR => Ok(AccessMode::ReadWrite),
        _ => Err(Errno::InvalidArgument),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field<const N: usize>(bytes: &[u8], offset: usize) -> [u8; N] {
        bytes[offset..offset + N].try_into().unwrap()
    }

    fn mode(class: NodeClass) -> u32 {
        u32::from_le_bytes(field(&Stat::new(class, 0, 0, 0).to_bytes(), 16))
    }

    #[test]
    fn create_with_exclusive_creates_a_new_file() {
        let opening = open_options(O_RDWR | O_CREAT | O_EXCL).unwrap();

        assert_eq!(opening.options.creation, Creation::CreateNew);
        assert_eq!(opening.options.access, AccessMode::ReadWrite);
        assert!(!opening.directory);
    }

    #[test]
    fn ignored_flags_do_not_change_the_opening() {
        let plain = open_options(O_WRONLY | O_APPEND | O_TRUNC).unwrap();
        let decorated = open_options(O_WRONLY | O_APPEND | O_TRUNC | O_IGNORED).unwrap();

        assert_eq!(plain, decorated);
        assert!(plain.options.append && plain.options.truncate);
    }

    #[test]
    fn an_unknown_flag_and_access_mode_three_are_refused() {
        assert_eq!(open_options(0o10_000_000), Err(Errno::InvalidArgument));
        assert_eq!(open_options(0o3), Err(Errno::InvalidArgument));
        assert_eq!(
            open_options(O_CREAT | O_DIRECTORY),
            Err(Errno::InvalidArgument)
        );
    }

    #[test]
    fn the_high_half_of_the_register_is_ignored() {
        assert_eq!(
            open_options(0xffff_ffff_0000_0000 | O_DIRECTORY).map(|o| o.directory),
            Ok(true)
        );
        assert!(is_current_directory(0xffff_ff9c));
        assert!(is_current_directory((-100_i64).cast_unsigned()));
        assert!(!is_current_directory(3));
    }

    #[test]
    fn close_on_exec_is_read_from_the_open_flags_and_dup3_flags() {
        assert!(open_options(O_RDONLY | O_CLOEXEC).unwrap().close_on_exec);
        assert!(!open_options(O_RDONLY).unwrap().close_on_exec);
        assert_eq!(dup3_close_on_exec(0), Ok(false));
        assert_eq!(dup3_close_on_exec(O_CLOEXEC), Ok(true));
        assert_eq!(dup3_close_on_exec(O_NONBLOCK), Err(Errno::InvalidArgument));
        assert_eq!(
            dup3_close_on_exec(O_CLOEXEC | O_APPEND),
            Err(Errno::InvalidArgument)
        );
    }

    fn dirent(name: &[u8], kind: DirentKind) -> Dirent<'_> {
        Dirent {
            inode: 0x0102_0304_0506_0708,
            offset: 3,
            kind,
            name,
        }
    }

    #[test]
    fn dirent_fields_follow_the_linux_dirent64_layout() {
        let mut bytes = [0xaa; 64];
        let length = dirent(b"sample", DirentKind::File)
            .write(&mut bytes)
            .unwrap();

        assert_eq!(length, 32);
        assert_eq!(u64::from_le_bytes(field(&bytes, 0)), 0x0102_0304_0506_0708);
        assert_eq!(u64::from_le_bytes(field(&bytes, 8)), 3);
        assert_eq!(u16::from_le_bytes(field(&bytes, 16)), 32);
        assert_eq!(bytes[18], 8);
        assert_eq!(&bytes[19..26], b"sample\0");
        assert!(bytes[26..32].iter().all(|byte| *byte == 0));
        assert_eq!(bytes[32], 0xaa);
    }

    #[test]
    fn a_directory_record_carries_dt_dir() {
        let mut bytes = [0; 32];
        dirent(b"dir", DirentKind::Directory)
            .write(&mut bytes)
            .unwrap();

        assert_eq!(bytes[18], 4);
    }

    #[test]
    fn a_record_length_is_a_multiple_of_eight_and_holds_the_terminating_zero() {
        for length in 0..40 {
            let name = vec![b'a'; length];
            let record = dirent(&name, DirentKind::File).record_len();

            assert_eq!(record % 8, 0, "{length}");
            assert!(record > 19 + length, "{length}");
            assert!(record < 19 + length + 1 + 8, "{length}");
        }
    }

    #[test]
    fn a_record_that_does_not_fit_leaves_the_target_untouched() {
        let mut bytes = [0xaa; 31];

        assert_eq!(dirent(b"sample", DirentKind::File).write(&mut bytes), None);
        assert!(bytes.iter().all(|byte| *byte == 0xaa));
    }

    #[test]
    fn getfl_reports_the_access_mode_and_append_of_the_description() {
        assert_eq!(status_flags(AccessMode::Read, false), 0);
        assert_eq!(status_flags(AccessMode::Write, false), 1);
        assert_eq!(status_flags(AccessMode::ReadWrite, false), 2);
        assert_eq!(status_flags(AccessMode::Write, true), 1 | 0o2000);
        assert_eq!(status_flags(AccessMode::ReadWrite, true), 2 | 0o2000);
    }

    #[test]
    fn stat_fields_follow_the_aarch64_layout() {
        let bytes = Stat::new(NodeClass::File, 10, 7, 9).to_bytes();

        assert_eq!(u64::from_le_bytes(field(&bytes, 0)), 7);
        assert_eq!(u64::from_le_bytes(field(&bytes, 8)), 9);
        assert_eq!(u32::from_le_bytes(field(&bytes, 20)), 1);
        assert_eq!(i64::from_le_bytes(field(&bytes, 48)), 10);
        assert_eq!(u32::from_le_bytes(field(&bytes, 56)), 4096);
        assert!(bytes[64..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn a_character_node_carries_its_device_and_no_size() {
        let device = Device::Random.number();
        let bytes = Stat::new(NodeClass::Character { device }, 5, 0, 0).to_bytes();

        assert_eq!(u64::from_le_bytes(field(&bytes, 32)), 0x109);
        assert_eq!(i64::from_le_bytes(field(&bytes, 48)), 0);
    }

    #[test]
    fn st_mode_names_the_node_kind_and_its_permissions() {
        assert_eq!(mode(NodeClass::File), 0o100_644);
        assert_eq!(mode(NodeClass::Directory), 0o40755);
        assert_eq!(mode(NodeClass::Character { device: 0 }), 0o20666);
    }
}
