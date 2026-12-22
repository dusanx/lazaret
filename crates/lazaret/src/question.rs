//! A firewall question as a macOS window: question.py's twin. lazaret runs itself as
//! lazaret-question with machine, host, hours, seconds. It prints the answer key (a A r d D R;
//! r+ or R+ with the checkbox) and exits 0, or exits 1 when closed without an answer.

use std::cell::{Cell, OnceCell};
use std::process::exit;
use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSButton, NSColor,
    NSControlStateValueOn, NSEvent, NSEventMask, NSEventModifierFlags, NSFont, NSFontAttributeName,
    NSForegroundColorAttributeName, NSImage, NSImageView, NSLayoutAttribute, NSLayoutConstraint,
    NSLayoutConstraintOrientation, NSLayoutRelation, NSStackView, NSStackViewDistribution,
    NSTextField, NSUserInterfaceLayoutOrientation, NSView, NSWindow, NSWindowDelegate,
    NSWindowStyleMask,
};
use objc2_foundation::{
    NSArray, NSAttributedString, NSData, NSDictionary, NSEdgeInsets, NSNotification, NSObject,
    NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer,
};

pub const NAME: &str = "lazaret-question";

/// Deny, then allow; the answers that last at the outer ends.
const KEYS: [u8; 6] = *b"DdRraA";
/// The answers the checkbox works with.
const RUN_KEYS: &[u8] = b"rR";
/// Escape on any keyboard layout.
const ESCAPE: u16 = 53;

struct Ivars {
    ready: Cell<bool>,
    all: Cell<bool>,
    left: Cell<u64>,
    buttons: OnceCell<Vec<Retained<NSButton>>>,
    every: OnceCell<Retained<NSButton>>,
    note: OnceCell<Retained<NSTextField>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LazaretQuestion"]
    #[ivars = Ivars]
    struct Question;

    impl Question {
        #[unsafe(method(clicked:))]
        fn clicked(&self, sender: &NSButton) {
            self.answer(KEYS[sender.tag() as usize]);
        }

        #[unsafe(method(toggled:))]
        fn toggled(&self, sender: &NSButton) {
            self.ivars().all.set(sender.state() == NSControlStateValueOn);
            self.enable();
        }
    }

    unsafe impl NSObjectProtocol for Question {}

    unsafe impl NSWindowDelegate for Question {
        #[unsafe(method(windowWillClose:))]
        fn will_close(&self, _: &NSNotification) {
            exit(1);
        }
    }
);

impl Question {
    fn answer(&self, key: u8) {
        let s = self.ivars();
        if s.ready.get() && (RUN_KEYS.contains(&key) || !s.all.get()) {
            println!("{}{}", key as char, if s.all.get() { "+" } else { "" });
            exit(0);
        }
    }

    fn enable(&self) {
        let s = self.ivars();
        for (b, key) in s.buttons.get().into_iter().flatten().zip(KEYS) {
            b.setEnabled(s.ready.get() && (RUN_KEYS.contains(&key) || !s.all.get()));
        }
        if let Some(every) = s.every.get() {
            every.setEnabled(s.ready.get());
        }
    }

    /// Once a second; the first one also makes the answers work.
    fn tick(&self) {
        let s = self.ivars();
        s.ready.set(true);
        self.enable();
        s.left.set(s.left.get().saturating_sub(1));
        if s.left.get() == 0 {
            exit(1);
        }
        self.show_note();
    }

    fn show_note(&self) {
        let s = self.ivars();
        if let Some(note) = s.note.get() {
            note.setStringValue(&NSString::from_str(&note_text(s.left.get(), s.ready.get())));
        }
    }
}

fn note_text(left: u64, ready: bool) -> String {
    let wait = if ready { "" } else { "  (wait...)" };
    format!("No answer in {left}s denies it for 5 minutes{wait}")
}

fn bold(text: &str, color: &NSColor, b: &NSButton) -> Retained<NSAttributedString> {
    let size = b.font().map_or(0.0, |f| f.pointSize());
    let font = NSFont::boldSystemFontOfSize(size);
    let keys = unsafe { [NSForegroundColorAttributeName, NSFontAttributeName] };
    let attrs = NSDictionary::from_slices(&keys, &[color as &AnyObject, &*font as &AnyObject]);
    unsafe {
        NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &NSString::from_str(text),
            Some(&attrs),
        )
    }
}

fn same_width(a: &NSView, b: &NSView) -> Retained<NSLayoutConstraint> {
    unsafe {
        NSLayoutConstraint::constraintWithItem_attribute_relatedBy_toItem_attribute_multiplier_constant(
            a,
            NSLayoutAttribute::Width,
            NSLayoutRelation::Equal,
            Some(b),
            NSLayoutAttribute::Width,
            1.0,
            0.0,
        )
    }
}

/// Holds the note at its widest text, so the countdown doesn't move the window's contents.
fn fix_width(note: &NSTextField, start: u64) {
    let mut widest: f64 = 0.0;
    for left in 0..=start.min(999) {
        note.setStringValue(&NSString::from_str(&note_text(left, false)));
        widest = widest.max(note.fittingSize().width);
    }
    note.addConstraint(&width(note, NSLayoutRelation::Equal, widest.ceil()));
}

fn width(v: &NSView, relation: NSLayoutRelation, points: f64) -> Retained<NSLayoutConstraint> {
    unsafe {
        NSLayoutConstraint::constraintWithItem_attribute_relatedBy_toItem_attribute_multiplier_constant(
            v,
            NSLayoutAttribute::Width,
            relation,
            None,
            NSLayoutAttribute::NotAnAttribute,
            1.0,
            points,
        )
    }
}

fn stack(
    views: &[&NSView],
    vertical: bool,
    spacing: f64,
    mtm: MainThreadMarker,
) -> Retained<NSStackView> {
    let s = NSStackView::stackViewWithViews(&NSArray::from_slice(views), mtm);
    s.setOrientation(if vertical {
        NSUserInterfaceLayoutOrientation::Vertical
    } else {
        NSUserInterfaceLayoutOrientation::Horizontal
    });
    s.setSpacing(spacing);
    if vertical {
        s.setAlignment(NSLayoutAttribute::Leading);
    }
    s
}

fn label(text: &str, mtm: MainThreadMarker) -> Retained<NSTextField> {
    NSTextField::labelWithString(&NSString::from_str(text), mtm)
}

pub fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [machine, host, hours, seconds] = args.as_slice() else {
        eprintln!("usage: {NAME} machine host hours seconds");
        return std::process::ExitCode::from(2);
    };
    let Some(mtm) = MainThreadMarker::new() else {
        return std::process::ExitCode::from(2);
    };
    let q: Retained<Question> = {
        let this = Question::alloc(mtm).set_ivars(Ivars {
            ready: Cell::new(false),
            all: Cell::new(false),
            left: Cell::new(seconds.parse().unwrap_or(60)),
            buttons: OnceCell::new(),
            every: OnceCell::new(),
            note: OnceCell::new(),
        });
        unsafe { msg_send![super(this), init] }
    };

    let who = label(&format!("Lazaret machine {machine} wants to reach"), mtm);
    let name = label(host, mtm);
    name.setFont(Some(&NSFont::boldSystemFontOfSize(20.0)));
    let note = label("", mtm);
    note.setTextColor(Some(&NSColor::secondaryLabelColor()));
    fix_width(&note, seconds.parse().unwrap_or(60));
    let every = unsafe {
        NSButton::checkboxWithTitle_target_action(
            &NSString::from_str("Same answer for every new domain until the machine stops"),
            Some(&q),
            Some(sel!(toggled:)),
            mtm,
        )
    };
    every.setRefusesFirstResponder(true);
    let last = stack(&[&note, &every], false, 16.0, mtm);
    // Any extra width goes between the note and the checkbox, which stays at the right edge.
    last.setDistribution(NSStackViewDistribution::EqualSpacing);
    let text = stack(&[&who, &name, &last], true, 10.0, mtm);
    text.addConstraint(&same_width(&last, &text));
    let mut head: Vec<Retained<NSView>> = Vec::new();
    let logo = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(crate::ask::LOGO_PNG));
    if let Some(logo) = logo {
        logo.setSize(NSSize::new(76.0, 76.0));
        head.push(Retained::into_super(Retained::into_super(
            NSImageView::imageViewWithImage(&logo, mtm),
        )));
    }
    head.push(Retained::into_super(text.clone()));
    let head = stack(
        &head.iter().map(|v| &**v).collect::<Vec<_>>(),
        false,
        16.0,
        mtm,
    );
    // The text column takes the width the buttons need beyond the logo.
    head.setDistribution(NSStackViewDistribution::Fill);
    text.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Horizontal);

    // Red to green, strongest at the ends: the answers that last. The Linux window's colours.
    let colors: [u32; 6] = [0xc01c28, 0x80272b, 0x582c2e, 0x315544, 0x2c694d, 0x1a7f4b];
    let labels = [
        "Deny always".to_string(),
        format!("Deny {hours}h"),
        "Deny this run".into(),
        "Allow this run".into(),
        format!("Allow {hours}h"),
        "Allow always".into(),
    ];
    let buttons: Vec<Retained<NSButton>> = (0..KEYS.len())
        .map(|i| {
            let title = format!("{}  {}", KEYS[i] as char, labels[i]);
            let b = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str(&title),
                    Some(&q),
                    Some(sel!(clicked:)),
                    mtm,
                )
            };
            b.setTag(i as isize);
            let rgb = |shift: u32| f64::from((colors[i] >> shift) & 0xff) / 255.0;
            b.setBezelColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                rgb(16),
                rgb(8),
                rgb(0),
                1.0,
            )));
            b.setAttributedTitle(&bold(&title, &NSColor::whiteColor(), &b));
            // Never focused, so Return and Space can't press one.
            b.setRefusesFirstResponder(true);
            b
        })
        .collect();
    let group = |range: std::ops::Range<usize>| {
        let views: Vec<&NSView> = buttons[range].iter().map(|b| &****b).collect();
        let s = stack(&views, false, 6.0, mtm);
        s.setDistribution(NSStackViewDistribution::FillEqually);
        s
    };
    let row = stack(&[&group(0..3), &group(3..6)], false, 24.0, mtm);
    row.setDistribution(NSStackViewDistribution::FillEqually);
    // Room around the bold labels: about 10 points more per button than they need.
    let wide = row.fittingSize().width + 60.0;
    row.addConstraint(&width(&row, NSLayoutRelation::GreaterThanOrEqual, wide));
    let root = stack(&[&head, &row], true, 22.0, mtm);
    // The buttons span the text above: logo on the left to the checkbox's end on the right.
    root.addConstraint(&same_width(&row, &head));
    root.setAlignment(NSLayoutAttribute::CenterX);
    root.setEdgeInsets(NSEdgeInsets {
        top: 24.0,
        left: 32.0,
        bottom: 26.0,
        right: 32.0,
    });

    let s = q.ivars();
    let _ = s.buttons.set(buttons);
    let _ = s.every.set(every);
    let _ = s.note.set(note);
    q.enable();
    q.show_note();

    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(400.0, 200.0)),
            NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str(&format!("lazaret {machine}")));
    window.setContentView(Some(&root));
    window.setContentSize(root.fittingSize());
    window.setDelegate(Some(ProtocolObject::from_ref(&*q)));
    window.center();

    let keys = {
        let q = q.clone();
        RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
            let e = unsafe { event.as_ref() };
            let mods = NSEventModifierFlags::Command
                | NSEventModifierFlags::Control
                | NSEventModifierFlags::Option;
            if e.keyCode() == ESCAPE {
                exit(1);
            }
            let ch = e.charactersIgnoringModifiers().map(|s| s.to_string());
            if let Some([k]) = ch.as_deref().map(str::as_bytes)
                && KEYS.contains(k)
                && !e.modifierFlags().intersects(mods)
            {
                q.answer(*k);
                return std::ptr::null_mut();
            }
            event.as_ptr()
        })
    };
    let _monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &keys)
    };
    let tick = {
        let q = q.clone();
        RcBlock::new(move |_: NonNull<NSTimer>| q.tick())
    };
    let _timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(1.0, true, &tick) };

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    window.makeKeyAndOrderFront(None);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    app.run();
    std::process::ExitCode::from(1)
}
