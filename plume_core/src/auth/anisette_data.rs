use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

use omnisette::remote_anisette_v3::NewIdentity;
use omnisette::{AnisetteConfiguration, AnisetteHeaders};

use crate::Error;

#[derive(Debug, Clone)]
pub struct AnisetteData {
    pub base_headers: HashMap<String, String>,
    pub generated_at: SystemTime,
    pub config: AnisetteConfiguration,
    /// Marten: the identity these headers are of while it is not yet the one on disk (`with_new_identity`).
    pub unsaved: Option<Arc<NewIdentity>>,
}

/// Marten: the anisette server's answer, or a failure after a minute. Its client and WebSocket have no limit of their own.
async fn in_time<T, E>(work: impl Future<Output = Result<T, E>>) -> Result<T, Error>
where
    Error: From<E>,
{
    let limit = std::time::Duration::from_secs(60);
    match tokio::time::timeout(limit, work).await {
        Ok(done) => Ok(done?),
        Err(_) => Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into()),
    }
}

impl AnisetteData {
    pub async fn new(config: AnisetteConfiguration) -> Result<Self, Error> {
        let mut b = AnisetteHeaders::get_anisette_headers_provider(config.clone())?;
        let base_headers = in_time(b.provider.get_authentication_headers()).await?;

        Ok(AnisetteData {
            base_headers,
            generated_at: SystemTime::now(),
            config,
            unsaved: None,
        })
    }

    /// Marten: a new machine identity in place of one Apple refuses. The one on disk stays until `keep_identity`.
    pub async fn with_new_identity(config: AnisetteConfiguration) -> Result<Self, Error> {
        let identity = in_time(NewIdentity::provision(&config)).await?;
        Self::of_unsaved(Arc::new(identity), config).await
    }

    async fn of_unsaved(identity: Arc<NewIdentity>, config: AnisetteConfiguration) -> Result<Self, Error> {
        Ok(AnisetteData {
            base_headers: in_time(identity.headers(&config)).await?,
            generated_at: SystemTime::now(),
            config,
            unsaved: Some(identity),
        })
    }

    /// Marten: writes a new identity in place of the computer's, once the whole sign-in is through. Nothing to do without one.
    pub fn keep_identity(&mut self) -> Result<(), Error> {
        if let Some(identity) = &self.unsaved {
            identity.keep(&self.config)?;
            self.unsaved = None;
        }
        Ok(())
    }

    pub fn needs_refresh(&self) -> bool {
        // Marten: a clock set back since then has no elapsed time; upstream panicked.
        self.generated_at.elapsed().map_or(true, |elapsed| elapsed.as_secs() > 60)
    }

    pub async fn refresh(&self) -> Result<Self, crate::Error> {
        // Marten: a sign-in waiting for a two-factor code goes on as the new identity, not as the refused one on disk.
        match &self.unsaved {
            Some(identity) => Self::of_unsaved(identity.clone(), self.config.clone()).await,
            None => Self::new(self.config.clone()).await,
        }
    }

    pub fn generate_headers(
        &self,
        cpd: bool,
        client_info: bool,
        app_info: bool,
    ) -> HashMap<String, String> {
        // Marten: upstream panicked on headers over 90 seconds old, which a slow answer between the sign-in's two steps makes them.
        // They are sent, and Apple says whether they still do.
        let mut headers = self.base_headers.clone();
        let old_client_info = headers.remove("X-Mme-Client-Info");

        if client_info {
            let client_info = match old_client_info {
                Some(v) => {
                    let temp = v.as_str();

                    temp.replace(
                        temp.split('<').nth(3).unwrap().split('>').nth(0).unwrap(),
                        "com.apple.AuthKit/1 (com.apple.akd/1.0)",
                    )
                }
                None => {
                    return headers;
                }
            };
            headers.insert("X-Mme-Client-Info".to_owned(), client_info.to_owned());
        }

        if app_info {
            headers.insert(
                "X-Apple-App-Info".to_owned(),
                "com.apple.gs.xcode.auth".to_owned(),
            );
            headers.insert("X-Xcode-Version".to_owned(), "11.2 (11B41)".to_owned());
        }

        if cpd {
            headers.insert("bootstrap".to_owned(), "true".to_owned());
            headers.insert("icscrec".to_owned(), "true".to_owned());
            headers.insert("loc".to_owned(), "en_GB".to_owned());
            headers.insert("pbe".to_owned(), "false".to_owned());
            headers.insert("prkgen".to_owned(), "true".to_owned());
            headers.insert("svct".to_owned(), "iCloud".to_owned());
        }

        headers
    }

    pub fn to_plist(&self, cpd: bool, client_info: bool, app_info: bool) -> plist::Dictionary {
        let mut plist = plist::Dictionary::new();
        for (key, value) in self.generate_headers(cpd, client_info, app_info).iter() {
            plist.insert(key.to_owned(), plist::Value::String(value.to_owned()));
        }

        plist
    }

    // Marten: the name is matched in any case, the value is returned as it is. Upstream lowercased the value too, and
    // gsa.apple.com answers a lowercased X-MMe-Client-Info with 403 before the password is checked.
    pub fn get_header(&self, header: &str) -> Result<String, Error> {
        self.generate_headers(true, true, true)
            .into_iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(header))
            .map(|(_, v)| v)
            .ok_or(Error::DeveloperSessionRequestFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_identity_replaces_the_one_on_disk_only_when_kept() {
        let dir = std::env::temp_dir().join(format!("plume-new-identity-{}", std::process::id()));
        let config = AnisetteConfiguration::new().set_configuration_path(dir.clone());
        let on_disk = || {
            let state = plist::Value::from_file(dir.join("state.plist")).unwrap();
            state.as_dictionary().unwrap().get("keychain_identifier").unwrap().clone()
        };
        NewIdentity::default().keep(&config).unwrap();
        let before = on_disk();

        let mut data = AnisetteData {
            base_headers: HashMap::new(),
            generated_at: SystemTime::now(),
            config,
            unsaved: Some(Arc::new(NewIdentity::default())),
        };
        assert_eq!(on_disk(), before, "a sign-in that ends half way leaves the identity alone");
        data.keep_identity().unwrap();
        let kept = on_disk();
        assert_ne!(kept, before, "the device id goes with its adi_pb");
        data.keep_identity().unwrap();
        assert_eq!(on_disk(), kept, "written once");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_header_value_keeps_its_case() {
        let client_info = "<MacBookPro17,1> <Mac OS X;27.2.1;26B131> <com.apple.AuthKit/1 (com.apple.akd/1.0)>";
        let data = AnisetteData {
            base_headers: HashMap::from([
                ("X-Mme-Client-Info".to_string(), client_info.to_string()),
                ("X-Apple-Locale".to_string(), "en_US".to_string()),
            ]),
            generated_at: SystemTime::now(),
            config: AnisetteConfiguration::new(),
            unsaved: None,
        };
        assert_eq!(data.get_header("x-mme-client-info").unwrap(), client_info);
        assert_eq!(data.get_header("X-APPLE-LOCALE").unwrap(), "en_US");
        assert!(data.get_header("x-missing").is_err());
    }
}
