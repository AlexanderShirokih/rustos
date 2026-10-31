//! E2E scoped-сессий: `open_root` выдаёт сессию-окно узла, и пути её кадров лежат
//! внутри окна. Сужение складывается по цепочке производных, а расширить окно обратно
//! производная сессия не может.

use alloc::{format, string::String, vec};

use filesystem_abi::{
    AccessMode, FileSystemError, NAME_MAX, NodeKind, OpenFlags, PATH_MAX, file_system,
};
use ipc::CallError;
use kernel_objects::{Session, SessionTransport};

use crate::filesystem::{
    BUFFER_SIZE, COMPONENT_DIRECTORY, IMAGE_FILE, IMAGE_FILE_BODY, buffer_head, connect,
    image_session, open, ram_session, walk_directory, write_all,
};

const WRITE_WINDOW: &str = "/scope-write";
const CHAIN_WINDOW: &str = "/scope-chain";
const ROOT_WINDOW: &str = "/scope-root";

fn open_root(
    client: &file_system::Client<SessionTransport>,
    text: &str,
) -> Result<Session<file_system::Protocol>, CallError<FileSystemError>> {
    client.open_root(text).wait().map(Session::from_session)
}

fn window_of(
    client: &file_system::Client<SessionTransport>,
    text: &str,
) -> Session<file_system::Protocol> {
    open_root(client, text).expect("window granted")
}

#[test_harness::test]
fn filesystem_scopes_a_session_to_an_image_directory() {
    let parent = connect(image_session());
    let scoped = connect(window_of(&parent, COMPONENT_DIRECTORY));

    let opened = open(&scoped, "/sample", AccessMode::Read, OpenFlags::NONE);
    test_harness::check_eq!(opened.info.kind, NodeKind::File);
    test_harness::check_eq!(opened.info.size, IMAGE_FILE_BODY.len() as u64);
    let unread = scoped.take_io_region(1).wait();
    test_harness::check_eq!(
        unread.err(),
        Some(CallError::Remote(FileSystemError::NoBuffer))
    );

    let mut buffer = vec![0; BUFFER_SIZE as usize];
    let count = scoped.read(opened.fd, 0, &mut buffer).expect("read ok");
    test_harness::check_eq!(buffer_head(&buffer, count as usize), IMAGE_FILE_BODY);

    let root = open(&scoped, "/", AccessMode::Read, OpenFlags::DIRECTORY);
    let names = walk_directory(&scoped, &mut buffer, root.fd);
    for expected in ["sample", "exec"] {
        test_harness::check!(names.iter().any(|name| name.as_str() == expected));
    }
}

#[test_harness::test]
fn filesystem_scoped_session_stays_inside_its_window() {
    let parent = connect(image_session());
    let scoped = connect(window_of(&parent, COMPONENT_DIRECTORY));

    let absolute = scoped
        .open(IMAGE_FILE, AccessMode::Read, OpenFlags::NONE)
        .wait();
    test_harness::check_eq!(
        absolute.err(),
        Some(CallError::Remote(FileSystemError::NotFound))
    );

    let escape = scoped
        .open("/../sample", AccessMode::Read, OpenFlags::NONE)
        .wait();
    test_harness::check_eq!(
        escape.err(),
        Some(CallError::Remote(FileSystemError::InvalidPath))
    );

    let mut tail = String::new();
    while tail.len() + COMPONENT_DIRECTORY.len() <= PATH_MAX {
        let room = PATH_MAX - tail.len() - 1;
        tail.push('/');
        tail.push_str(&"p".repeat(room.min(NAME_MAX)));
    }
    let overflow = scoped.open(&tail, AccessMode::Read, OpenFlags::NONE).wait();
    test_harness::check_eq!(
        overflow.err(),
        Some(CallError::Remote(FileSystemError::InvalidPath))
    );

    let unscoped = parent.open(&tail, AccessMode::Read, OpenFlags::NONE).wait();
    test_harness::check_eq!(
        unscoped.err(),
        Some(CallError::Remote(FileSystemError::NotFound))
    );
}

#[test_harness::test]
fn filesystem_scoped_windows_narrow_and_compose() {
    let client = connect(ram_session());

    let outer = format!("{CHAIN_WINDOW}/outer");
    let inner = format!("{outer}/inner");
    for directory in [CHAIN_WINDOW, outer.as_str(), inner.as_str()] {
        open(
            &client,
            directory,
            AccessMode::Read,
            OpenFlags::CREATE | OpenFlags::DIRECTORY,
        );
    }
    let leaf = open(
        &client,
        &format!("{inner}/leaf"),
        AccessMode::ReadWrite,
        OpenFlags::CREATE,
    );
    let payload = b"windowed";
    write_all(&client, &leaf, 0, payload);

    let first = connect(window_of(&client, &format!("{CHAIN_WINDOW}/outer")));
    let scoped = connect(window_of(&first, "/inner"));
    let reached = open(&scoped, "/leaf", AccessMode::Read, OpenFlags::NONE);
    test_harness::check_eq!(reached.info.size, payload.len() as u64);

    let outside = scoped
        .open("/inner/leaf", AccessMode::Read, OpenFlags::NONE)
        .wait();
    test_harness::check_eq!(
        outside.err(),
        Some(CallError::Remote(FileSystemError::NotFound))
    );

    drop(scoped);
    drop(first);
    let alive = client.stat(leaf.fd).wait().expect("stat ok");
    test_harness::check_eq!(alive.size, payload.len() as u64);
}

#[test_harness::test]
fn filesystem_scoped_session_writes_through_its_window() {
    let client = connect(ram_session());
    open(
        &client,
        WRITE_WINDOW,
        AccessMode::Read,
        OpenFlags::CREATE | OpenFlags::DIRECTORY,
    );

    let scoped = connect(window_of(&client, WRITE_WINDOW));

    let created = open(&scoped, "/fresh", AccessMode::ReadWrite, OpenFlags::CREATE);
    let payload = b"through the window";
    write_all(&scoped, &created, 0, payload);
    let outer = open(
        &client,
        &format!("{WRITE_WINDOW}/fresh"),
        AccessMode::Read,
        OpenFlags::NONE,
    );
    test_harness::check_eq!(outer.info.size, payload.len() as u64);
    test_harness::check_eq!(outer.info.volume, created.info.volume);
    test_harness::check_eq!(outer.info.node, created.info.node);

    scoped
        .rename("/fresh", "/renamed")
        .wait()
        .expect("rename ok");

    scoped
        .unlink("/renamed", NodeKind::File)
        .wait()
        .expect("unlink ok");

    let removed = client
        .open(
            &format!("{WRITE_WINDOW}/renamed"),
            AccessMode::Read,
            OpenFlags::NONE,
        )
        .wait();
    test_harness::check_eq!(
        removed.err(),
        Some(CallError::Remote(FileSystemError::NotFound))
    );
}

#[test_harness::test]
fn filesystem_open_root_accepts_any_existing_node() {
    let parent = connect(image_session());

    let file = connect(window_of(&parent, IMAGE_FILE));
    let opened = open(&file, "/", AccessMode::Read, OpenFlags::NONE);
    test_harness::check_eq!(opened.info.kind, NodeKind::File);
    test_harness::check_eq!(opened.info.size, IMAGE_FILE_BODY.len() as u64);
    test_harness::check_eq!(
        file.open("/child", AccessMode::Read, OpenFlags::NONE)
            .wait()
            .err(),
        Some(CallError::Remote(FileSystemError::NotADirectory))
    );
    test_harness::check_eq!(
        open_root(&parent, "/absent-window").err(),
        Some(CallError::Remote(FileSystemError::NotFound))
    );

    let scoped = connect(window_of(&parent, "/"));
    let opened = open(&scoped, IMAGE_FILE, AccessMode::Read, OpenFlags::NONE);
    test_harness::check_eq!(opened.info.size, IMAGE_FILE_BODY.len() as u64);
}

#[test_harness::test]
fn filesystem_scoped_session_cannot_name_its_own_root() {
    let client = connect(ram_session());
    open(
        &client,
        ROOT_WINDOW,
        AccessMode::Read,
        OpenFlags::CREATE | OpenFlags::DIRECTORY,
    );
    let scoped = connect(window_of(&client, ROOT_WINDOW));

    let removed = scoped.unlink("/", NodeKind::Directory).wait();
    test_harness::check_eq!(
        removed,
        Err(CallError::Remote(FileSystemError::InvalidPath))
    );
    let moved = scoped.rename("/", "/inside").wait();
    test_harness::check_eq!(moved, Err(CallError::Remote(FileSystemError::InvalidPath)));
    let onto = scoped.rename("/inside", "/").wait();
    test_harness::check_eq!(onto, Err(CallError::Remote(FileSystemError::InvalidPath)));

    let alive = open(&client, ROOT_WINDOW, AccessMode::Read, OpenFlags::DIRECTORY);
    test_harness::check_eq!(alive.info.kind, NodeKind::Directory);

    client
        .unlink(ROOT_WINDOW, NodeKind::Directory)
        .wait()
        .expect("unlink ok");

    let recreated = scoped
        .open("/", AccessMode::ReadWrite, OpenFlags::CREATE)
        .wait();
    test_harness::check_eq!(
        recreated.err(),
        Some(CallError::Remote(FileSystemError::NotFound))
    );
}
