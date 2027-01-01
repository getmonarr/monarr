//! Transfer the broker's checked, read-only file description over the same
//! local socket. The client acknowledges the metadata frame before sendmsg,
//! so a plain stream read cannot accidentally consume the descriptor.
use crate::payload::{invalid, Object};
use rustix::fs::{fcntl_getfl, OFlags};
use rustix::io::{fcntl_setfd, FdFlags};
use rustix::net::{
    recvmsg, sendmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags,
};
use std::fs::File;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt, Interest};
use tokio::net::UnixStream;

fn validate(file: &File, object: &Object) -> io::Result<()> {
    let m = file.metadata()?;
    let flags = fcntl_getfl(file)?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if flags.contains(OFlags::PATH) {
        return Err(invalid("unexpected path descriptor"));
    }
    if !m.is_file()
        || m.nlink() == 0
        || m.dev() != object.device
        || m.ino() != object.inode
        || m.len() != object.size
        || (flags & OFlags::ACCMODE) != OFlags::RDONLY
    {
        return Err(invalid("invalid read descriptor"));
    }
    Ok(())
}

pub(super) async fn send(stream: &mut UnixStream, object: &Object, file: &File) -> io::Result<()> {
    validate(file, object)?;
    if stream.read_u8().await? != b'P' {
        return Err(invalid("missing pin acknowledgement"));
    }
    let stream = &*stream;
    stream
        .async_io(Interest::WRITABLE, || {
            let fds = [file.as_fd()];
            let mut buf = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = SendAncillaryBuffer::new(&mut buf);
            if !control.push(SendAncillaryMessage::ScmRights(&fds)) {
                return Err(invalid("insufficient control buffer"));
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let flags = SendFlags::NOSIGNAL;
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let flags = SendFlags::empty();
            if sendmsg(stream, &[IoSlice::new(b"R")], &mut control, flags)? != 1 {
                return Err(invalid("failed to transmit read descriptor"));
            }
            Ok(())
        })
        .await
}

pub(super) async fn receive(stream: &mut UnixStream, object: &Object) -> io::Result<File> {
    stream.write_u8(b'P').await?;
    let stream = &*stream;
    let file = stream
        .async_io(Interest::READABLE, || {
            let mut marker = [0; 1];
            let mut buf = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = RecvAncillaryBuffer::new(&mut buf);
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let flags = RecvFlags::CMSG_CLOEXEC;
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let flags = RecvFlags::empty();
            let reply = recvmsg(
                stream,
                &mut [IoSliceMut::new(&mut marker)],
                &mut control,
                flags,
            )?;
            if reply.bytes != 1
                || marker != *b"R"
                || reply
                    .flags
                    .intersects(ReturnFlags::CTRUNC | ReturnFlags::TRUNC)
            {
                return Err(invalid("malformed read descriptor message"));
            }
            let mut file = None;
            for message in control.drain() {
                let RecvAncillaryMessage::ScmRights(fds) = message else {
                    return Err(invalid("unexpected ancillary data"));
                };
                for fd in fds {
                    if file.is_some() {
                        return Err(invalid("multiple read descriptors"));
                    }
                    fcntl_setfd(&fd, FdFlags::CLOEXEC)?;
                    file = Some(File::from(fd));
                }
            }
            file.ok_or_else(|| invalid("missing read descriptor"))
        })
        .await?;
    validate(&file, object)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(file: &File) -> io::Result<Object> {
        let m = file.metadata()?;
        Ok(Object {
            object_id: "fixture".into(),
            device: m.dev(),
            inode: m.ino(),
            size: m.len(),
            bindings: 1,
            sha256: String::new(),
            pieces_root: String::new(),
        })
    }

    #[test]
    fn reject_writable_unlinked_and_mismatched_descriptors() -> io::Result<()> {
        let temp = tempfile::NamedTempFile::new()?;
        let object = identity(temp.as_file())?;
        assert!(validate(temp.as_file(), &object).is_err());
        let reader = File::open(temp.path())?;
        validate(&reader, &object)?;
        let other = tempfile::NamedTempFile::new()?;
        assert!(validate(&File::open(other.path())?, &object).is_err());
        assert!(validate(
            &reader,
            &Object {
                size: 1,
                ..object.clone()
            }
        )
        .is_err());
        temp.close()?;
        assert!(validate(&reader, &object).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_reply_bytes_never_substitute_for_scm_rights() -> io::Result<()> {
        let (mut a, mut b) = UnixStream::pair()?;
        let temp = tempfile::NamedTempFile::new()?;
        let object = identity(temp.as_file())?;
        let spoof = async {
            assert_eq!(b.read_u8().await?, b'P');
            b.write_u8(b'R').await
        };
        let (result, sent) = tokio::join!(receive(&mut a, &object), spoof);
        sent?;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        Ok(())
    }
}
