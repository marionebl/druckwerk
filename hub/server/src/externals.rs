//! Identifiers owned by the printer vendor that the bridge needs. hub/externals.py holds the same values for the Python
//! parts and the shell scripts; hub/tests/test_externals.py keeps the two in step.

pub const PLUGIN_VERSION: &str = "02.05.00.56";
pub const PLUGIN_URL: &str = "https://public-cdn.bblmw.com/upgrade/studio/plugins/02.05.00.56/8b2ace6050/linux_02.05.00.56.zip";
pub const PLUGIN_SHA256: &str = "2450272e480abe8f52e13cc5814eafb095ddd24c420240c611c7d5fe6a6a4567";
pub const PLUGIN_LIBS: [&str; 5] =
    ["libbambu_networking.so", "libBambuSource.so", "libagora_rtc_sdk.so", "libagora-fdkaac.so", "liblive555.so"];
/// The bridge's existence check runs outside qemu's -L prefix and needs host-side paths for the first two.
pub const PLUGIN_HOST_LINKED: usize = 2;

pub const CLOUD_API_BASE: &str = "https://api.bambulab.com";
pub const CLOUD_HEADERS: [(&str, &str); 5] = [
    ("X-BBL-Client-Name", "OrcaSlicer"),
    ("X-BBL-Client-Type", "slicer"),
    ("X-BBL-Client-Version", "02.05.00.00"),
    ("User-Agent", "bambu_network_agent/02.05.00.00"),
    ("Content-Type", "application/json"),
];
pub const CLOUD_NAME: &str = "Bambu";
/// The G-code header names a printer with the vendor in front of the model.
pub const GCODE_MODEL_PREFIX: &str = "bambulab";
/// Domain of the vendor integration for Home Assistant; its entity ids are the first choice for a printer's prefix.
pub const HA_VENDOR_DOMAIN: &str = "bambu_lab";
