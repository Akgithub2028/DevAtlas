use super::{store, tools, vault};
use crate::{catalog, ipc::Locations};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use openidconnect::{
    core::{
        CoreAuthenticationFlow, CoreClient, CoreJsonWebKeySet, CoreJwsSigningAlgorithm,
        CoreProviderMetadata,
    },
    reqwest::{self, blocking::Client, Url},
    AccessTokenHash, AuthorizationCode, ClientId, CsrfToken, IssuerUrl, JsonWebKey, Nonce,
    OAuth2TokenResponse, PkceCodeChallenge, RedirectUrl, RefreshToken, Scope, TokenResponse,
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    os::unix::fs::OpenOptionsExt,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CONFIG: &str = "developer-pro.json";
const CALLBACK: &str = "/oauth/callback";
const APPLICATION: &str = "io.github.devatlas.DevAtlas";
const MAX_TOKEN: usize = 16 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
    issuer: String,
    client_id: String,
    callback_port: u16,
    service: String,
    scope: String,
}

#[derive(Deserialize, Serialize)]
struct Session {
    subject: String,
    refresh: String,
}

fn secure_url(value: &str) -> io::Result<Url> {
    let url = Url::parse(value).map_err(|_| store::error("invalid account URL"))?;
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(store::error(
            "account URLs must use HTTPS without credentials or query parameters",
        ));
    }
    Ok(url)
}

impl Config {
    fn validate(&self) -> io::Result<()> {
        secure_url(&self.issuer)?;
        if secure_url(&self.service)?.path() != "/"
            || self.callback_port < 1024
            || !(1..=128).contains(&self.client_id.len())
            || !self
                .client_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            || !(1..=256).contains(&self.scope.len())
            || !self
                .scope
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-:/".contains(&c))
            || matches!(self.scope.as_str(), "openid" | "profile" | "email")
        {
            return Err(store::error(
                "invalid public client, unprivileged loopback port or API scope",
            ));
        }
        Ok(())
    }

    fn load(locations: &Locations) -> io::Result<Self> {
        let path = locations.config.join(CONFIG);
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(store::error("invalid account configuration file"));
        }
        let mut bytes = Vec::new();
        file.take(8193).read_to_end(&mut bytes)?;
        if bytes.len() > 8192 {
            return Err(store::error("account configuration exceeds its size limit"));
        }
        let config: Self = serde_json::from_slice(&bytes)?;
        config.validate()?;
        Ok(config)
    }

    fn save(&self, locations: &Locations) -> io::Result<()> {
        self.validate()?;
        let path = locations.config.join(CONFIG);
        let staging = locations
            .config
            .join(format!(".account-{}", catalog::random_id()?));
        let result = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .mode(0o600)
                .create_new(true)
                .open(&staging)?;
            serde_json::to_writer(&mut file, self)?;
            file.sync_all()?;
            fs::rename(&staging, &path)?;
            File::open(&locations.config)?.sync_all()
        })();
        if result.is_err() && staging.exists() {
            let _ = fs::remove_file(staging);
        }
        result
    }

    fn key(&self) -> String {
        let value = serde_json::to_vec(self).expect("valid account settings");
        blake3::hash(&value).to_hex().to_string()
    }

    fn http(&self) -> io::Result<Client> {
        let builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(12));
        #[cfg(feature = "pipe-tests")]
        let builder = if let Some(ca) = std::env::var_os("DEVATLAS_TEST_ACCOUNT_CA") {
            let cert = reqwest::Certificate::from_pem(&fs::read(ca)?)
                .map_err(|_| store::error("invalid test CA"))?;
            builder.add_root_certificate(cert)
        } else {
            builder
        };
        builder
            .build()
            .map_err(|_| store::error("unable to configure TLS account client"))
    }

    fn discover(&self, http: &Client) -> io::Result<CoreProviderMetadata> {
        let issuer =
            IssuerUrl::new(self.issuer.clone()).map_err(|_| store::error("invalid issuer"))?;
        let metadata = CoreProviderMetadata::discover(&issuer, http)
            .map_err(|_| store::error("OpenID provider discovery failed"))?;
        secure_url(metadata.authorization_endpoint().as_str())?;
        secure_url(
            metadata
                .token_endpoint()
                .ok_or_else(|| store::error("OpenID token endpoint is unavailable"))?
                .as_str(),
        )?;
        Ok(metadata)
    }
}

fn secret(config: &Config, verb: &str) -> Command {
    let mut command = Command::new(vault::secret_tool());
    command.arg(verb);
    if verb == "store" {
        command.arg("--label=DevAtlas Developer Pro refresh token");
    }
    command.args(["application", APPLICATION, "developer-pro", &config.key()]);
    command
}

fn session(config: &Config) -> io::Result<Option<Session>> {
    let output = tools::bounded(&mut secret(config, "lookup"), 25, MAX_TOKEN + 1024)?;
    if !output.status.success() {
        return Ok(None);
    }
    let found: Session = serde_json::from_slice(&output.bytes)
        .map_err(|_| store::error("invalid saved account session"))?;
    if found.refresh.is_empty()
        || found.refresh.len() > MAX_TOKEN
        || found.subject.is_empty()
        || found.subject.len() > 256
    {
        return Err(store::error("invalid saved account session"));
    }
    Ok(Some(found))
}

fn save_session(config: &Config, subject: String, refresh: &RefreshToken) -> io::Result<()> {
    if subject.is_empty()
        || subject.len() > 256
        || refresh.secret().is_empty()
        || refresh.secret().len() > MAX_TOKEN
    {
        return Err(store::error("invalid account session"));
    }
    let bytes = serde_json::to_vec(&Session {
        subject,
        refresh: refresh.secret().to_owned(),
    })?;
    let result = tools::exchange(&mut secret(config, "store"), 25, 1024, Some(bytes))?;
    if !result.status.success() {
        return Err(store::error(
            "Secret Service could not store the refresh token",
        ));
    }
    Ok(())
}

fn clear_session(config: &Config) -> io::Result<()> {
    let output = tools::bounded(&mut secret(config, "clear"), 25, 1024)?;
    if !output.status.success() {
        return Err(store::error(
            "Secret Service could not clear the account session",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: String,
}

#[derive(Deserialize)]
struct AccessClaims {
    iss: String,
    client_id: String,
    sub: String,
    token_use: String,
    exp: u64,
    iat: u64,
    nbf: Option<u64>,
    scope: String,
}

fn verify_access(
    token: &str,
    config: &Config,
    keys: &CoreJsonWebKeySet,
    subject: &str,
) -> io::Result<()> {
    if cognito_subject(
        token,
        &config.issuer,
        &config.client_id,
        &config.scope,
        keys,
    )
    .is_ok_and(|actual| actual == subject)
    {
        return Ok(());
    }
    Err(store::error("access token verification failed"))
}

#[doc(hidden)]
pub fn cognito_subject(
    token: &str,
    issuer: &str,
    client_id: &str,
    scope: &str,
    keys: &CoreJsonWebKeySet,
) -> io::Result<String> {
    let verify = || -> Option<String> {
        if token.len() > MAX_TOKEN {
            return None;
        }
        let (body, signature) = token.rsplit_once('.')?;
        let (header, payload) = body.split_once('.')?;
        let header: Header = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).ok()?).ok()?;
        if header.alg != "RS256" || header.kid.is_empty() {
            return None;
        }
        let mut matching = keys
            .keys()
            .iter()
            .filter(|key| key.key_id().is_some_and(|id| id.as_str() == header.kid));
        let key = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        key.verify_signature(
            &CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            body.as_bytes(),
            &URL_SAFE_NO_PAD.decode(signature).ok()?,
        )
        .ok()?;
        let claims: AccessClaims =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        (claims.iss == issuer
            && claims.client_id == client_id
            && claims.token_use == "access"
            && !claims.sub.is_empty()
            && claims.sub.len() <= 256
            && claims
                .sub
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
            && claims.exp > now
            && claims.iat <= now + 60
            && claims.nbf.is_none_or(|start| start <= now)
            && claims
                .scope
                .split_ascii_whitespace()
                .any(|received| received == scope))
        .then_some(claims.sub)
    };
    verify().ok_or_else(|| store::error("access token verification failed"))
}

fn callback_request(
    stream: &mut TcpStream,
    port: u16,
    state: &CsrfToken,
) -> io::Result<Option<AuthorizationCode>> {
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let until = Instant::now() + Duration::from_secs(2);
    let mut header = [0; 8192];
    let mut length = 0;
    let text = loop {
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() || length == header.len() {
            return Ok(None);
        }
        stream.set_read_timeout(Some(remaining))?;
        let read = stream.read(&mut header[length..])?;
        if read == 0 {
            return Ok(None);
        }
        length += read;
        if let Some(end) = header[..length]
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
        {
            break std::str::from_utf8(&header[..end])
                .map_err(|_| store::error("invalid callback HTTP header"))?;
        }
    };
    let mut lines = text.split("\r\n");
    let request = lines.next().unwrap_or_default();
    let mut host = None;
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("host") && host.replace(value.trim().to_owned()).is_some() {
                return Ok(None);
            }
        }
    }
    let parts = request.split_ascii_whitespace().collect::<Vec<_>>();
    let valid_host = format!("localhost:{port}");
    let optional = (|| {
        let ["GET", path, "HTTP/1.1"] = parts.as_slice() else {
            return None;
        };
        if host.as_deref() != Some(valid_host.as_str()) || !path.starts_with("/oauth/callback?") {
            return None;
        }
        let url = Url::parse(&format!("http://localhost:{port}{path}")).ok()?;
        if url.path() != CALLBACK {
            return None;
        }
        let mut returned_state = None;
        let mut code = None;
        for (name, value) in url.query_pairs() {
            match name.as_ref() {
                "state" if returned_state.is_none() => returned_state = Some(value.into_owned()),
                "code" if code.is_none() && !value.is_empty() && value.len() <= 2048 => {
                    code = Some(value.into_owned())
                }
                "state" | "code" | "error" => return None,
                _ => {}
            }
        }
        if returned_state.as_deref() != Some(state.secret().as_str()) {
            return None;
        }
        code.map(AuthorizationCode::new)
    })();
    let (status, body) = if optional.is_some() {
        ("200 OK", "You can return to DevAtlas to finish signing in.")
    } else {
        (
            "400 Bad Request",
            "DevAtlas could not accept this sign-in callback.",
        )
    };
    write!(stream, "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{body}", body.len())?;
    Ok(optional)
}

fn wait_for_code(
    listener: &TcpListener,
    port: u16,
    state: &CsrfToken,
) -> io::Result<AuthorizationCode> {
    listener.set_nonblocking(true)?;
    let until = Instant::now() + Duration::from_secs(180);
    while Instant::now() < until {
        match listener.accept() {
            Ok((mut stream, peer)) if peer.ip().is_loopback() => {
                if let Ok(Some(code)) = callback_request(&mut stream, port, state) {
                    return Ok(code);
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(40))
            }
            Err(error) => return Err(error),
        }
    }
    Err(store::error("sign-in callback expired"))
}

fn sign_in(config: &Config) -> io::Result<String> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, config.callback_port))?;
    let http = config.http()?;
    let metadata = config.discover(&http)?;
    let keys = metadata.jwks().clone();
    let redirect = RedirectUrl::new(format!(
        "http://localhost:{}{CALLBACK}",
        config.callback_port
    ))
    .map_err(|_| store::error("invalid loopback callback"))?;
    let client =
        CoreClient::from_provider_metadata(metadata, ClientId::new(config.client_id.clone()), None)
            .set_redirect_uri(redirect);
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let (url, state, nonce) = client
        .authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        )
        .add_scope(Scope::new(config.scope.clone()))
        .set_pkce_challenge(challenge)
        .url();
    let result = Command::new(tools::program("/usr/bin/xdg-open"))
        .arg(url.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    thread::spawn(move || {
        let _ = result.wait_with_output();
    });
    let code = wait_for_code(&listener, config.callback_port, &state)?;
    let tokens = client
        .exchange_code(code)
        .map_err(|_| store::error("missing OpenID token endpoint"))?
        .set_pkce_verifier(verifier)
        .request(&http)
        .map_err(|_| store::error("authorization code exchange failed"))?;
    let id_token = tokens
        .id_token()
        .ok_or_else(|| store::error("OpenID ID token is missing"))?;
    let verifier = client.id_token_verifier();
    let claims = id_token
        .claims(&verifier, &nonce)
        .map_err(|_| store::error("OpenID ID token verification failed"))?;
    if let Some(expected) = claims.access_token_hash() {
        let mismatch = || store::error("OpenID access token hash verification failed");
        let actual = AccessTokenHash::from_token(
            tokens.access_token(),
            id_token.signing_alg().map_err(|_| mismatch())?,
            id_token.signing_key(&verifier).map_err(|_| mismatch())?,
        )
        .map_err(|_| mismatch())?;
        if actual != *expected {
            return Err(mismatch());
        }
    }
    let subject = claims.subject().as_str();
    verify_access(tokens.access_token().secret(), config, &keys, subject)?;
    let refresh = tokens
        .refresh_token()
        .ok_or_else(|| store::error("OpenID refresh token is missing"))?;
    save_session(config, subject.into(), refresh)?;
    Ok(subject.into())
}

pub(super) struct Authorized {
    http: Client,
    origin: Url,
    access: String,
    pub subject: String,
}

impl Authorized {
    pub fn from_locations(locations: &Locations) -> io::Result<Self> {
        let _lock = store::lock(&locations.state.join("account.lock"))?;
        Self::new(&Config::load(locations)?)
    }

    fn new(config: &Config) -> io::Result<Self> {
        let session =
            session(config)?.ok_or_else(|| store::error("sign in to Developer Pro first"))?;
        let http = config.http()?;
        let metadata = config.discover(&http)?;
        let keys = metadata.jwks().clone();
        let client = CoreClient::from_provider_metadata(
            metadata,
            ClientId::new(config.client_id.clone()),
            None,
        );
        let refresh = RefreshToken::new(session.refresh);
        let tokens = client
            .exchange_refresh_token(&refresh)
            .map_err(|_| store::error("missing OpenID token endpoint"))?
            .request(&http)
            .map_err(|_| store::error("account session refresh failed"))?;
        let access = tokens.access_token().secret();
        verify_access(access, config, &keys, &session.subject)?;
        if let Some(refresh) = tokens.refresh_token() {
            save_session(config, session.subject.clone(), refresh)?;
        }
        Ok(Self {
            http,
            origin: secure_url(&config.service)?,
            access: access.to_owned(),
            subject: session.subject,
        })
    }

    pub fn request<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        method: reqwest::Method,
        body: Option<Vec<u8>>,
        limit: usize,
    ) -> io::Result<T> {
        let url = self
            .origin
            .join(path)
            .map_err(|_| store::error("invalid account service route"))?;
        if url.origin() != self.origin.origin() {
            return Err(store::error("invalid account service origin"));
        }
        let request = self.http.request(method, url).bearer_auth(&self.access);
        let request = if let Some(bytes) = body {
            request
                .header("Content-Type", "application/json")
                .body(bytes)
        } else {
            request
        };
        let output = request
            .send()
            .map_err(|_| store::error("account service unavailable"))?;
        let status = output.status();
        let mut bytes = Vec::new();
        output.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        if !status.is_success() {
            let detail: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
            let code = detail
                .get("error")
                .and_then(serde_json::Value::as_str)
                .filter(|code| {
                    code.len() <= 64
                        && code
                            .bytes()
                            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
                })
                .unwrap_or("request_rejected");
            return Err(io::Error::other(format!(
                "account service returned {} ({code})",
                status.as_u16()
            )));
        }
        if bytes.len() > limit {
            return Err(store::error(
                "account service response exceeds its size limit",
            ));
        }
        if bytes.is_empty() {
            Ok(serde_json::from_slice(b"null")?)
        } else {
            Ok(serde_json::from_slice(&bytes)?)
        }
    }

    pub fn storage_request(
        &self,
        grant: &super::control_protocol::Grant,
        method: reqwest::Method,
    ) -> io::Result<reqwest::blocking::RequestBuilder> {
        let url =
            Url::parse(&grant.url).map_err(|_| store::error("invalid object transfer URL"))?;
        let host = url.host_str().unwrap_or_default();
        let service = url.origin() == self.origin.origin();
        let storage = host.ends_with(".amazonaws.com") || host.ends_with(".amazonaws.com.cn");
        if !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || !(service || storage)
            || url.scheme() != "https"
        {
            return Err(store::error("untrusted object transfer URL"));
        }
        let mut request = self.http.request(method, url);
        for (name, value) in &grant.headers {
            if !matches!(
                name.to_ascii_lowercase().as_str(),
                "content-length"
                    | "content-type"
                    | "if-none-match"
                    | "x-amz-checksum-sha256"
                    | "x-amz-sdk-checksum-algorithm"
                    | "x-amz-checksum-mode"
                    | "host"
            ) {
                return Err(store::error("unsupported signed object transfer header"));
            }
            request = request.header(name, value);
        }
        Ok(request)
    }
}

fn service(config: &Config, path: &str, method: reqwest::Method) -> io::Result<serde_json::Value> {
    Authorized::new(config)?.request(path, method, None, 1024 * 1024)
}

pub(super) fn command(locations: &Locations, args: Vec<OsString>) -> io::Result<()> {
    locations.prepare()?;
    let args = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| store::error("invalid account command argument"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    if let ["configure", issuer, client_id, port, service_url, scope] = args.as_slice() {
        let _lock = store::lock(&locations.state.join("account.lock"))?;
        if let Ok(previous) = Config::load(locations) {
            if session(&previous)?.is_some() {
                return Err(store::error(
                    "sign out before changing Developer Pro configuration",
                ));
            }
        }
        let config = Config {
            issuer: (*issuer).into(),
            client_id: (*client_id).into(),
            callback_port: port
                .parse()
                .map_err(|_| store::error("invalid callback port"))?,
            service: (*service_url).into(),
            scope: (*scope).into(),
        };
        config.save(locations)?;
        return store::print(&serde_json::json!({"configured": true}));
    }
    if args == ["status"] && !locations.config.join(CONFIG).exists() {
        return store::print(&serde_json::json!({"configured": false, "signed_in": false}));
    }
    let _lock = store::lock(&locations.state.join("account.lock"))?;
    let config = Config::load(locations)?;
    let result = match args.as_slice() {
        ["status"] => serde_json::json!({"configured": true, "signed_in": session(&config)?.is_some()}),
        ["sign-in"] => serde_json::json!({"signed_in": true, "subject": sign_in(&config)?}),
        ["sign-out"] => {
            if session(&config)?.is_some() { clear_session(&config)?; }
            serde_json::json!({"signed_in": false})
        }
        ["export"] => service(&config, "/v1/account/export", reqwest::Method::GET)?,
        ["delete", "--yes"] => {
            let result = service(&config, "/v1/account", reqwest::Method::DELETE)?;
            clear_session(&config)?;
            result
        }
        ["revoke-device", id] if store::id(id) => service(&config, &format!("/v1/devices/{id}"), reqwest::Method::DELETE)?,
        ["billing", "status"] => service(&config, "/v1/billing/status", reqwest::Method::GET)?,
        ["billing", "checkout"] => service(&config, "/v1/billing/checkout", reqwest::Method::POST)?,
        ["billing", "manage"] => service(&config, "/v1/billing/portal", reqwest::Method::POST)?,
        _ => return Err(store::error("usage: devatlas account configure ISSUER CLIENT_ID PORT SERVICE SCOPE | status | sign-in | sign-out | export | delete --yes | revoke-device DEVICE_ID")),
    };
    store::print(&result)
}
