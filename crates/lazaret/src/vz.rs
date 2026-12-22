//! The hypervisor on macOS. A signed copy of lazaret, named lazaret-vmm, runs one VM with
//! Apple's Virtualization framework. It takes the part of Cloud Hypervisor's command line
//! that lazaret uses and serves the same hybrid vsock socket, so the rest of lazaret works
//! as on Linux.

use std::cell::OnceCell;
use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::{OnceLock, mpsc};
use std::thread;

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, define_class, msg_send};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSRunLoop, NSString, NSURL};
use objc2_virtualization::{
    VZDiskImageCachingMode, VZDiskImageStorageDeviceAttachment, VZDiskImageSynchronizationMode,
    VZFileSerialPortAttachment, VZGenericPlatformConfiguration, VZLinuxBootLoader,
    VZStorageDeviceConfiguration, VZVirtioBlockDeviceConfiguration,
    VZVirtioConsoleDeviceSerialPortConfiguration, VZVirtioEntropyDeviceConfiguration,
    VZVirtioSocketConnection, VZVirtioSocketDevice, VZVirtioSocketDeviceConfiguration,
    VZVirtioSocketListener, VZVirtioSocketListenerDelegate, VZVirtualMachine,
    VZVirtualMachineConfiguration, VZVirtualMachineDelegate,
};

use crate::downloads::sha256_file;
use lazaret_proto::GATEWAY_PORT;

pub const NAME: &str = "lazaret-vmm";

const ENTITLEMENTS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>com.apple.security.virtualization</key>
    <true/>
</dict>
</plist>
"#;

/// Puts a copy of this lazaret in `dir` as lazaret-vmm, signed with the entitlement the
/// framework requires. Redone whenever this lazaret changes.
pub fn install(dir: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("find this program: {e}"))?;
    let want = sha256_file(&exe)?;
    let (vmm, source) = (dir.join(NAME), dir.join(format!("{NAME}.source")));
    if vmm.is_file() && fs::read_to_string(&source).is_ok_and(|s| s.trim() == want) {
        return Ok(());
    }
    let tmp = dir.join(format!("{NAME}.{}", std::process::id()));
    let plist = dir.join(format!("{NAME}.entitlements.{}", std::process::id()));
    let result = (|| {
        fs::copy(&exe, &tmp)
            .map_err(|e| format!("copy {} to {}: {e}", exe.display(), tmp.display()))?;
        fs::write(&plist, ENTITLEMENTS).map_err(|e| format!("write {}: {e}", plist.display()))?;
        let out = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--entitlements"])
            .arg(&plist)
            .arg(&tmp)
            .output()
            .map_err(|e| format!("run codesign: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "codesign failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        fs::rename(&tmp, &vmm).map_err(|e| format!("put {} in place: {e}", vmm.display()))?;
        fs::write(&source, format!("{want}\n"))
            .map_err(|e| format!("write {}: {e}", source.display()))
    })();
    let _ = fs::remove_file(&tmp);
    let _ = fs::remove_file(&plist);
    result
}

/// Whether this Mac can run nested VMs. Only for macOS 15 and newer.
pub fn nested_supported() -> bool {
    // SAFETY: a class property, no VM involved.
    unsafe { VZGenericPlatformConfiguration::isNestedVirtualizationSupported() }
}

struct Disk {
    path: PathBuf,
    readonly: bool,
    serial: String,
}

#[derive(Default)]
struct Args {
    kernel: PathBuf,
    initramfs: PathBuf,
    cmdline: String,
    cpus: usize,
    nested: bool,
    memory: u64,
    serial: PathBuf,
    disks: Vec<Disk>,
    /// None for helper boots, as Cloud Hypervisor without --vsock.
    vsock: Option<PathBuf>,
}

/// "a=1,b=2" as pairs; a value may not hold ',' or '=' (start.rs refuses such paths).
fn pairs(value: &str) -> Vec<(&str, &str)> {
    value
        .split(',')
        .map(|p| p.split_once('=').unwrap_or((p, "")))
        .collect()
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut a = Args::default();
    let mut i = 0;
    while i < args.len() {
        let opt = args[i].as_str();
        // Each option takes the values up to the next option; only --disk takes several.
        let mut values = Vec::new();
        i += 1;
        while i < args.len() && !args[i].starts_with("--") {
            values.push(args[i].as_str());
            i += 1;
        }
        let one = || match values[..] {
            [v] => Ok(v),
            _ => Err(format!("{opt} takes one value")),
        };
        match opt {
            "--kernel" => a.kernel = one()?.into(),
            "--initramfs" => a.initramfs = one()?.into(),
            "--cmdline" => a.cmdline = one()?.into(),
            "--console" => {}
            "--cpus" => {
                for (k, v) in pairs(one()?) {
                    match k {
                        "boot" => a.cpus = v.parse().map_err(|_| format!("--cpus {v}"))?,
                        "nested" => a.nested = v == "on",
                        _ => return Err(format!("--cpus: unknown {k}")),
                    }
                }
            }
            "--memory" => {
                for (k, v) in pairs(one()?) {
                    let mib = v.strip_suffix('M').and_then(|n| n.parse::<u64>().ok());
                    match (k, mib) {
                        ("size", Some(mib)) => a.memory = mib << 20,
                        _ => return Err(format!("--memory: {k}={v}")),
                    }
                }
            }
            "--serial" => match pairs(one()?)[..] {
                [("file", path)] => a.serial = path.into(),
                _ => return Err("--serial: only file=PATH".into()),
            },
            "--vsock" => {
                for (k, v) in pairs(one()?) {
                    match k {
                        "socket" => a.vsock = Some(v.into()),
                        "cid" => {}
                        _ => return Err(format!("--vsock: unknown {k}")),
                    }
                }
            }
            "--disk" => {
                for value in &values {
                    let mut d = Disk {
                        path: PathBuf::new(),
                        readonly: false,
                        serial: String::new(),
                    };
                    for (k, v) in pairs(value) {
                        match k {
                            "path" => d.path = v.into(),
                            "readonly" => d.readonly = v == "on",
                            "serial" => d.serial = v.into(),
                            "image_type" | "sparse" => {}
                            _ => return Err(format!("--disk: unknown {k}")),
                        }
                    }
                    a.disks.push(d);
                }
            }
            _ => return Err(format!("unknown option {opt}")),
        }
    }
    if a.kernel.as_os_str().is_empty() || a.serial.as_os_str().is_empty() || a.cpus == 0 {
        return Err("--kernel, --serial and --cpus are required".into());
    }
    Ok(a)
}

/// Runs the VM until the guest powers off.
pub fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = parse(&args).and_then(|a| start(&a));
    if let Err(e) = result {
        eprintln!("{NAME}: {e}");
        return ExitCode::FAILURE;
    }
    // Callbacks run on the main queue, which this run loop drains; the delegate exits.
    NSRunLoop::mainRunLoop().run();
    ExitCode::FAILURE
}

/// The VM and what it needs kept alive; only on the main thread (the VM's queue).
struct Vm {
    _machine: Retained<VZVirtualMachine>,
    _delegate: Retained<Delegate>,
    vsock: Option<(
        Retained<VZVirtioSocketDevice>,
        Retained<VZVirtioSocketListener>,
    )>,
}

thread_local! {
    static VM: OnceCell<Vm> = const { OnceCell::new() };
}

/// Where guest connections to the gateway port go: Cloud Hypervisor's <socket>_<port>.
static GATEWAY: OnceLock<PathBuf> = OnceLock::new();

fn url(p: &Path) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy()))
}

fn error(e: &NSError) -> String {
    e.localizedDescription().to_string()
}

fn start(a: &Args) -> Result<(), String> {
    // As Cloud Hypervisor: the serial file starts empty.
    fs::write(&a.serial, b"").map_err(|e| format!("{}: {e}", a.serial.display()))?;
    let listener = match &a.vsock {
        Some(path) => {
            let _ = fs::remove_file(path);
            let mut gateway = path.clone().into_os_string();
            gateway.push(format!("_{GATEWAY_PORT}"));
            let _ = GATEWAY.set(gateway.into());
            Some(
                UnixListener::bind(path)
                    .map_err(|e| format!("listen on {}: {e}", path.display()))?,
            )
        }
        None => None,
    };
    let vm = configure(a)?;
    VM.with(|cell| {
        let _ = cell.set(vm);
    });
    if let Some(listener) = listener {
        thread::spawn(move || {
            for c in listener.incoming().flatten() {
                thread::spawn(move || client(c));
            }
        });
    }
    Ok(())
}

fn configure(a: &Args) -> Result<Vm, String> {
    // SAFETY: called on the main thread before the run loop; every object is used from the
    // main queue only, as the framework requires.
    unsafe {
        let boot =
            VZLinuxBootLoader::initWithKernelURL(VZLinuxBootLoader::alloc(), &url(&a.kernel));
        if !a.initramfs.as_os_str().is_empty() {
            boot.setInitialRamdiskURL(Some(&url(&a.initramfs)));
        }
        boot.setCommandLine(&NSString::from_str(&a.cmdline));

        let config = VZVirtualMachineConfiguration::new();
        config.setBootLoader(Some(&boot));
        config.setCPUCount(a.cpus);
        config.setMemorySize(a.memory);
        if a.nested {
            if !nested_supported() {
                return Err("nested VMs need an Apple M3 or newer and macOS 15 or newer".into());
            }
            let platform = VZGenericPlatformConfiguration::new();
            platform.setNestedVirtualizationEnabled(true);
            config.setPlatform(&platform);
        }

        let attachment = VZFileSerialPortAttachment::initWithURL_append_error(
            VZFileSerialPortAttachment::alloc(),
            &url(&a.serial),
            true,
        )
        .map_err(|e| format!("serial {}: {}", a.serial.display(), error(&e)))?;
        let serial = VZVirtioConsoleDeviceSerialPortConfiguration::new();
        serial.setAttachment(Some(&attachment));
        config.setSerialPorts(&NSArray::from_retained_slice(&[Retained::into_super(
            serial,
        )]));

        let mut disks = Vec::new();
        for d in &a.disks {
            disks.push(disk(d)?);
        }
        config.setStorageDevices(&NSArray::from_retained_slice(&disks));
        if a.vsock.is_some() {
            config.setSocketDevices(&NSArray::from_retained_slice(&[Retained::into_super(
                VZVirtioSocketDeviceConfiguration::new(),
            )]));
        }
        config.setEntropyDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZVirtioEntropyDeviceConfiguration::new(),
        )]));
        config
            .validateWithError()
            .map_err(|e| format!("VM settings: {}", error(&e)))?;

        let machine = VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &config);
        let delegate = Delegate::new();
        machine.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        let vsock = machine
            .socketDevices()
            .firstObject()
            .and_then(|d| d.downcast::<VZVirtioSocketDevice>().ok())
            .map(|device| {
                let listener = VZVirtioSocketListener::new();
                listener.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
                device.setSocketListener_forPort(&listener, GATEWAY_PORT);
                (device, listener)
            });

        let started = block2::RcBlock::new(|err: *mut NSError| {
            if let Some(e) = err.as_ref() {
                eprintln!("{NAME}: start: {}", error(e));
                std::process::exit(1);
            }
        });
        machine.startWithCompletionHandler(&started);
        Ok(Vm {
            _machine: machine,
            _delegate: delegate,
            vsock,
        })
    }
}

fn disk(d: &Disk) -> Result<Retained<VZStorageDeviceConfiguration>, String> {
    // SAFETY: plain object construction on the main thread.
    unsafe {
        // Not Apple's default (automatic), which corrupted ext4 in Linux guests (UTM #4840).
        // Full: a guest flush reaches the drive, so ext4's journal holds over a power cut.
        let attachment =
            VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_cachingMode_synchronizationMode_error(
                VZDiskImageStorageDeviceAttachment::alloc(),
                &url(&d.path),
                d.readonly,
                VZDiskImageCachingMode::Cached,
                VZDiskImageSynchronizationMode::Full,
            )
        .map_err(|e| format!("disk {}: {}", d.path.display(), error(&e)))?;
        let dev = VZVirtioBlockDeviceConfiguration::initWithAttachment(
            VZVirtioBlockDeviceConfiguration::alloc(),
            &attachment,
        );
        // The guest finds its disks by this serial.
        dev.setBlockDeviceIdentifier(&NSString::from_str(&d.serial));
        Ok(Retained::into_super(dev))
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Delegate has no Drop.
    #[unsafe(super(NSObject))]
    #[name = "LazaretVmmDelegate"]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl VZVirtualMachineDelegate for Delegate {
        #[unsafe(method(guestDidStopVirtualMachine:))]
        fn guest_stopped(&self, _vm: &VZVirtualMachine) {
            std::process::exit(0);
        }

        #[unsafe(method(virtualMachine:didStopWithError:))]
        fn stopped_with_error(&self, _vm: &VZVirtualMachine, err: &NSError) {
            eprintln!("{NAME}: the VM stopped: {}", error(err));
            std::process::exit(1);
        }
    }

    unsafe impl VZVirtioSocketListenerDelegate for Delegate {
        #[unsafe(method(listener:shouldAcceptNewConnection:fromSocketDevice:))]
        fn should_accept(
            &self,
            _listener: &VZVirtioSocketListener,
            conn: &VZVirtioSocketConnection,
            _device: &VZVirtioSocketDevice,
        ) -> bool {
            accept_gateway(conn)
        }
    }
);

impl Delegate {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        // SAFETY: NSObject's init.
        unsafe { msg_send![super(this), init] }
    }
}

/// The connection's descriptor, duplicated, so the framework's object can be closed.
fn take_fd(conn: &VZVirtioSocketConnection) -> io::Result<OwnedFd> {
    // SAFETY: the descriptor is valid until close(), and we duplicate it before that.
    unsafe {
        let fd = BorrowedFd::borrow_raw(conn.fileDescriptor()).try_clone_to_owned();
        conn.close();
        fd
    }
}

/// A guest connection to the gateway port: hand it to the gateway's Unix socket.
fn accept_gateway(conn: &VZVirtioSocketConnection) -> bool {
    let (Ok(fd), Some(path)) = (take_fd(conn), GATEWAY.get()) else {
        return false;
    };
    let guest = UnixStream::from(fd);
    thread::spawn(move || match UnixStream::connect(path) {
        Ok(host) => splice(guest, host),
        Err(e) => eprintln!("{NAME}: gateway {}: {e}", path.display()),
    });
    true
}

/// One host client, as Cloud Hypervisor: "CONNECT <port>\n", then "OK <port>\n" and bytes.
fn client(mut host: UnixStream) {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while line.len() < 64 {
        match host.read(&mut byte) {
            Ok(1) if byte[0] == b'\n' => break,
            Ok(1) => line.push(byte[0]),
            _ => return,
        }
    }
    let port = std::str::from_utf8(&line)
        .ok()
        .and_then(|l| l.strip_prefix("CONNECT "))
        .and_then(|p| p.parse::<u32>().ok());
    let Some(port) = port else { return };
    // Refused or failed: closing without a reply is what Cloud Hypervisor does.
    if let Ok(guest) = connect_guest(port)
        && host.write_all(format!("OK {port}\n").as_bytes()).is_ok()
    {
        splice(host, guest);
    }
}

/// Asks the main queue for a connection to the guest's `port` and waits for it.
fn connect_guest(port: u32) -> Result<UnixStream, String> {
    let (tx, rx) = mpsc::channel();
    DispatchQueue::main().exec_async(move || {
        let done = block2::RcBlock::new(
            move |conn: *mut VZVirtioSocketConnection, err: *mut NSError| {
                // SAFETY: the framework passes valid pointers or null.
                let result = match unsafe { (conn.as_ref(), err.as_ref()) } {
                    (Some(c), _) => take_fd(c).map_err(|e| e.to_string()),
                    (None, Some(e)) => Err(error(e)),
                    (None, None) => Err("no connection".into()),
                };
                let _ = tx.send(result);
            },
        );
        VM.with(|vm| {
            if let Some((device, _)) = vm.get().and_then(|vm| vm.vsock.as_ref()) {
                // SAFETY: on the main queue, the VM's queue.
                unsafe { device.connectToPort_completionHandler(port, &done) };
            }
        });
    });
    let fd = rx.recv().map_err(|_| "the VM is gone".to_string())??;
    Ok(UnixStream::from(fd))
}

/// Copies both ways until both sides are done; an end of input becomes a half close.
fn splice(a: UnixStream, b: UnixStream) {
    let (Ok(a2), Ok(b2)) = (a.try_clone(), b.try_clone()) else {
        return;
    };
    let other = thread::spawn(move || pump(a2, b2));
    pump(b, a);
    let _ = other.join();
}

fn pump(mut from: UnixStream, mut to: UnixStream) {
    let _ = io::copy(&mut from, &mut to);
    let _ = to.shutdown(Shutdown::Write);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_what_start_passes() {
        let args: Vec<String> = [
            "--kernel",
            "/c/Image",
            "--initramfs",
            "/c/initramfs.cpio",
            "--cmdline",
            "console=hvc0 quiet",
            "--cpus",
            "boot=2,nested=off",
            "--memory",
            "size=2048M",
            "--serial",
            "file=/m/serial.log",
            "--console",
            "off",
            "--disk",
            "path=/m/base.ext4,readonly=on,sparse=off,serial=lazaret-base,image_type=raw",
            "path=/m/system.ext4,serial=lazaret-system,image_type=raw",
            "path=/m/home.ext4,serial=lazaret-home,image_type=raw",
            "--vsock",
            "cid=3,socket=/r/vsock.sock",
        ]
        .map(String::from)
        .to_vec();
        let a = parse(&args).unwrap();
        assert_eq!((a.cpus, a.nested, a.memory), (2, false, 2 << 30));
        assert_eq!(a.cmdline, "console=hvc0 quiet");
        assert_eq!(a.disks.len(), 3);
        assert!(a.disks[0].readonly && !a.disks[1].readonly);
        assert_eq!(a.disks[2].serial, "lazaret-home");
        assert_eq!(a.vsock.as_deref(), Some(Path::new("/r/vsock.sock")));
        assert!(parse(&["--memory".into(), "size=2G".into()]).is_err());
        assert!(parse(&["--net".into(), "x".into()]).is_err());
    }
}
