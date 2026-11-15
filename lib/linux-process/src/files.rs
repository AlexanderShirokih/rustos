//! Флаги `openat`, начало отсчёта `lseek`, узлы устройств и `struct stat` AArch64.

use filesystem_abi::AccessMode;
use posix::{Creation, Errno, OpenOptions, Whence};
use syscall::PAGE_SIZE;

const AT_FDCWD: i32 = -100;

/// Флаг `newfstatat`, с которым пустой путь называет сам `dirfd`.
pub const AT_EMPTY_PATH: u64 = 0x1000;

/// Флаг `newfstatat`, который вызов принимает без действия.
pub const AT_SYMLINK_NOFOLLOW: u64 = 0x100;

const O_ACCMODE: u32 = 0o3;
const O_RDONLY: u32 = 0o0;
const O_WRONLY: u32 = 0o1;
const O_RDWR: u32 = 0o2;
const O_CREAT: u32 = 0o100;
const O_EXCL: u32 = 0o200;
const O_NOCTTY: u32 = 0o400;
const O_TRUNC: u32 = 0o1000;
const O_APPEND: u32 = 0o2000;
const O_NONBLOCK: u32 = 0o4000;
const O_DIRECTORY: u32 = 0o40000;
const O_LARGEFILE: u32 = 0o400_000;
const O_CLOEXEC: u32 = 0o2_000_000;

const O_IGNORED: u32 = O_NOCTTY | O_NONBLOCK | O_LARGEFILE | O_CLOEXEC;
const O_KNOWN: u32 = O_ACCMODE | O_CREAT | O_EXCL | O_TRUNC | O_APPEND | O_DIRECTORY | O_IGNORED;

const SEEK_SET: u64 = 0;
const SEEK_CUR: u64 = 1;
const SEEK_END: u64 = 2;

const S_IFCHR: u32 = 0o020_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;

const FILE_PERMISSIONS: u32 = 0o644;
const DIRECTORY_PERMISSIONS: u32 = 0o755;
const DEVICE_PERMISSIONS: u32 = 0o666;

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

/// Флаги `openat` из младших 32 бит регистра. Неизвестный бит, режим доступа 3 и `O_CREAT`
/// вместе с `O_DIRECTORY` дают `InvalidArgument`.
pub fn open_options(flags: u64) -> Result<Opening, Errno> {
    let flags = u32::try_from(flags & u64::from(u32::MAX)).map_err(|_| Errno::InvalidArgument)?;
    if flags & !O_KNOWN != 0 {
        return Err(Errno::InvalidArgument);
    }

    let set = |flag: u32| flags & flag != 0;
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

/// `dirfd` из младших 32 бит регистра называет текущий каталог.
pub fn is_current_directory(dirfd: u64) -> bool {
    dirfd & u64::from(u32::MAX) == u64::from(AT_FDCWD.cast_unsigned())
}

fn access(flags: u32) -> Result<AccessMode, Errno> {
    match flags & O_ACCMODE {
        O_RDONLY => Ok(AccessMode::Read),
        O_WRONLY => Ok(AccessMode::Write),
        O_RDWR => Ok(AccessMode::ReadWrite),
        _ => Err(Errno::InvalidArgument),
    }
}

fn put(bytes: &mut [u8], offset: usize, field: &[u8]) {
    if let Some(target) = bytes.get_mut(offset..offset + field.len()) {
        target.copy_from_slice(field);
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
        let opening = open_options(u64::from(O_RDWR | O_CREAT | O_EXCL)).unwrap();

        assert_eq!(opening.options.creation, Creation::CreateNew);
        assert_eq!(opening.options.access, AccessMode::ReadWrite);
        assert!(!opening.directory);
    }

    #[test]
    fn ignored_flags_do_not_change_the_opening() {
        let plain = open_options(u64::from(O_WRONLY | O_APPEND | O_TRUNC)).unwrap();
        let decorated = open_options(u64::from(O_WRONLY | O_APPEND | O_TRUNC | O_IGNORED)).unwrap();

        assert_eq!(plain, decorated);
        assert!(plain.options.append && plain.options.truncate);
    }

    #[test]
    fn an_unknown_flag_and_access_mode_three_are_refused() {
        assert_eq!(open_options(0o10_000_000), Err(Errno::InvalidArgument));
        assert_eq!(open_options(0o3), Err(Errno::InvalidArgument));
        assert_eq!(
            open_options(u64::from(O_CREAT | O_DIRECTORY)),
            Err(Errno::InvalidArgument)
        );
    }

    #[test]
    fn the_high_half_of_the_register_is_ignored() {
        assert_eq!(
            open_options(0xffff_ffff_0000_0000 | u64::from(O_DIRECTORY)).map(|o| o.directory),
            Ok(true)
        );
        assert!(is_current_directory(0xffff_ff9c));
        assert!(is_current_directory((-100_i64).cast_unsigned()));
        assert!(!is_current_directory(3));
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
