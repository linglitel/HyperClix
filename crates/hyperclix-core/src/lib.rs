//! Cross-platform HyperClix identity, transport, and flat session engine.
pub mod account;
pub mod features;
pub mod net;
pub mod paths;
pub mod session;
pub mod sys;
pub mod transport;

pub use account::{
    Account, AccountSummary, LOCAL_DEVICE_TYPE, RefreshedProfile,
    qr::{QrLogin, QrLoginInfo},
};
pub use features::{
    apps::PhoneApp,
    calling::{
        CallAudioRequest, CallController, CallDirection, CallPhase, CallSnapshot, MicEndpoint,
    },
    camera::{CameraCodec, CameraFeed, CameraOptions, CameraPreview, CameraStream},
    clipboard::{Clipboard, ClipboardContent, ClipboardFile},
    desktop::{
        AppOptions, AudioFocus, DropReceipt, MouseAction, Screen, ScreenConfig, ScreenEvent,
    },
    mishare::{
        FileInfo, MiShare, TransferDirection, TransferEvent, TransferSummary, TransferTask,
        TransferredFile,
    },
    phone::PhoneControl,
    relay::{RelayApp, RelayContent, RelayKind, RelayMonitor},
};
pub use net::NetBindTarget;
pub use session::{
    ConnectOptions, CoreEvent, Session, SessionState, SessionSummary,
    channel::{Channel, ChannelEvent},
    upgrade::WifiCapabilities,
};
pub use sys::{
    ble::is_ble_unreachable,
    wifi::{WifiConcurrencyInfo, probe_wifi_concurrency},
};
pub use transport::{
    discovery::{BleDevice, LanEndpoint},
    link::LinkKind,
};
