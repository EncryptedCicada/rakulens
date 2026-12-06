#[derive(Debug, Clone, Copy)]
#[repr(u16)]
pub enum StringId {
    Manufacturer = 0,
    Model = 1,
    Description = 2,
    Version = 3,
    Uri = 4,
    SerialNumber = 5,
}

impl StringId {
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Manufacturer => "Manufacturer",
            Self::Model => "Model",
            Self::Description => "Description",
            Self::Version => "Version",
            Self::Uri => "URI",
            Self::SerialNumber => "Serial Number",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AccessoryConfig {
    pub manufacturer: String,
    pub model: String,
    pub description: Option<String>,
    pub version: Option<String>,
    /// URL displayed as a source for a companion app on the Android side when matching app is not installed.
    ///
    /// <div class="warning">Validity checks are not performed on this field. It is the user's responsibility to make sure the format is valid.</div>
    pub uri: Option<String>,
    pub serial_number: Option<String>,
}

/// AOA manufacturer string of the Rakulens Android app.
///
/// \[**NOTE**\]: Must match `manufacturer` in the Android app's `accessory_filter.xml`,
/// otherwise Android won't offer to open the app when the accessory attaches.
pub const RAKULENS_MANUFACTURER: &str = "Rakulens";
/// AOA model string of the Rakulens Android app. Same matching rules as above.
pub const RAKULENS_MODEL: &str = "Rakulens Android";

impl AccessoryConfig {
    /// AOA configuration identifying the Rakulens host to the Rakulens Android app.
    pub fn rakulens() -> Self {
        Self::new(RAKULENS_MANUFACTURER, RAKULENS_MODEL)
            .with_description("Rakulens USB webcam host")
            .with_version(env!("CARGO_PKG_VERSION"))
    }

    /// Creates a minimal AOA configuration with essential fields.
    pub fn new(manufacturer: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            manufacturer: manufacturer.into(),
            model: model.into(),
            description: None,
            version: None,
            uri: None,
            serial_number: None,
        }
    }

    /// Set the description for an AOA configuration
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the version for an AOA configuration
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// Set the uri for an AOA configuration
    pub fn with_uri(mut self, uri: impl Into<String>) -> Self {
        self.uri = Some(uri.into());
        self
    }

    /// Set the serial number for an AOA configuration
    pub fn with_serial_number(mut self, serial_number: impl Into<String>) -> Self {
        self.serial_number = Some(serial_number.into());
        self
    }
}
