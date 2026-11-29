use super::{editor::map_checkout, repository::Checkout, runs, store, tools};
use crate::{catalog::Root, linux};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io,
    path::Path,
    process::Command,
};

const DOCKER: &str = "/usr/bin/docker";
const LIMIT: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    services: BTreeMap<String, Service>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Service {
    image: String,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    profiles: Vec<String>,
    #[serde(default, rename = "init")]
    _init: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Snapshot {
    pub schema: u32,
    pub file: String,
    pub digest: String,
    pub project: String,
    pub profiles: BTreeSet<String>,
    pub selected: BTreeSet<String>,
    pub images: BTreeMap<String, Image>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Image {
    pub reference: String,
    pub id: String,
}

fn safe_name(value: &str) -> bool {
    value.len() <= 63
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
}

fn safe_image(value: &str) -> bool {
    value.len() <= 200
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:@".contains(&b))
}

fn image_id(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn docker() -> Command {
    let mut docker = Command::new(DOCKER);
    docker
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("DOCKER_HOST", "unix:///var/run/docker.sock")
        .env("DOCKER_CONFIG", "/var/empty/devatlas-docker");
    docker
}

fn local_image(reference: &str) -> io::Result<String> {
    if !safe_image(reference) {
        return Err(store::error("invalid local image reference"));
    }
    let output = tools::bounded(
        docker().args([
            "image",
            "inspect",
            "--format",
            "{{.Id}} {{json (index .Config \"Volumes\")}}",
            "--",
            reference,
        ]),
        4,
        4096,
    )?;
    let text = std::str::from_utf8(&output.bytes)
        .unwrap_or_default()
        .trim();
    let (id, volumes) = text.split_once(' ').unwrap_or_default();
    if !output.status.success() || !image_id(id) || !matches!(volumes, "null" | "{}") {
        return Err(store::error(
            "selected image is missing locally or declares volumes",
        ));
    }
    Ok(id.into())
}

fn empty_project(project: &str) -> io::Result<()> {
    let filter = format!("label=com.docker.compose.project={project}");
    let result = tools::bounded(
        docker().args(["container", "ls", "-a", "-q", "--filter", &filter]),
        4,
        4096,
    )?;
    if !result.status.success() || !result.bytes.is_empty() {
        return Err(store::error(
            "Compose project must have no existing containers",
        ));
    }
    let filter = format!("label=com.docker.compose.project={project}");
    for kind in ["volume", "network"] {
        let result = tools::bounded(
            docker().args([kind, "ls", "-q", "--filter", &filter]),
            4,
            4096,
        )?;
        if !result.status.success() || !result.bytes.is_empty() {
            return Err(store::error("Compose project already owns Docker objects"));
        }
    }
    Ok(())
}

fn config(dir: &File, path: &str) -> io::Result<(Config, String)> {
    if !path.ends_with(".json") {
        return Err(store::error(
            "Compose adapter requires explicit JSON configuration",
        ));
    }
    let file = store::file(dir, path, false)?;
    let bytes = linux::read_bounded(&file, LIMIT)?;
    if bytes.len() > LIMIT || bytes.contains(&b'$') {
        return Err(store::error(
            "Compose config exceeds limits or contains environment interpolation",
        ));
    }
    let config: Config = serde_json::from_slice(&bytes)?;
    let digest = blake3::hash(&bytes).to_hex().to_string();
    if runs::version(dir, path)?.digest != digest
        || config.services.is_empty()
        || config.services.len() > 16
    {
        return Err(store::error(
            "Compose config changed or exceeds its service limit",
        ));
    }
    for (name, service) in &config.services {
        if !safe_name(name)
            || !safe_image(&service.image)
            || service.depends_on.len() > 16
            || service.profiles.len() > 8
            || service.profiles.iter().any(|profile| !safe_name(profile))
            || service
                .depends_on
                .iter()
                .any(|dependency| !config.services.contains_key(dependency))
        {
            return Err(store::error("unsupported Compose service fields"));
        }
    }
    Ok((config, digest))
}

fn closure<'a>(
    config: &'a Config,
    selected: &BTreeSet<String>,
) -> io::Result<BTreeMap<&'a str, &'a Service>> {
    let mut resolved = BTreeMap::new();
    let mut pending: Vec<_> = selected.iter().map(String::as_str).collect();
    while let Some(name) = pending.pop() {
        let (name, service) = config
            .services
            .get_key_value(name)
            .ok_or_else(|| store::error("selected Compose service is absent"))?;
        if resolved.insert(name.as_str(), service).is_none() {
            pending.extend(service.depends_on.iter().map(String::as_str));
        }
    }
    Ok(resolved)
}

impl Snapshot {
    pub fn capture(root: &Root, file: &str, project: &str, services: &[&str]) -> io::Result<Self> {
        if services.is_empty() || services.len() > 16 || !safe_name(project) {
            return Err(store::error("invalid Compose project or service selection"));
        }
        let (config, digest) = config(&root.open()?, file)?;
        let selected = services
            .iter()
            .map(|service| (*service).to_owned())
            .collect();
        let mut images = BTreeMap::new();
        let mut profiles = BTreeSet::new();
        for (name, service) in closure(&config, &selected)? {
            images.insert(
                name.into(),
                Image {
                    reference: service.image.clone(),
                    id: local_image(&service.image)?,
                },
            );
            profiles.extend(service.profiles.iter().cloned());
        }
        Ok(Self {
            schema: 1,
            file: file.into(),
            digest,
            project: project.into(),
            profiles,
            selected,
            images,
        })
    }

    pub fn validate(&self, dir: &File) -> io::Result<()> {
        if self.schema != 1
            || !safe_name(&self.project)
            || !self.file.ends_with(".json")
            || self.digest.len() != 64
            || !self.digest.bytes().all(|b| b.is_ascii_hexdigit())
            || self.selected.is_empty()
            || self.selected.len() > 16
            || self.images.len() > 16
            || self.profiles.len() > 16
            || self.profiles.iter().any(|v| !safe_name(v))
            || self.selected.iter().any(|v| !self.images.contains_key(v))
            || self.images.iter().any(|(service, image)| {
                !safe_name(service) || !safe_image(&image.reference) || !image_id(&image.id)
            })
        {
            return Err(store::error("invalid Compose snapshot fields"));
        }
        store::allowed(dir, &self.file, false)
    }

    fn check(&self, dir: &File, file: &str) -> io::Result<Vec<u8>> {
        let (config, digest) = config(dir, file)?;
        let closure = closure(&config, &self.selected)?;
        if self.digest != digest || closure.len() != self.images.len() {
            return Err(store::error("Compose file or service closure changed"));
        }
        let mut profiles = BTreeSet::new();
        for (name, service) in closure {
            profiles.extend(service.profiles.iter().cloned());
            let image = self
                .images
                .get(name)
                .ok_or_else(|| store::error("Compose dependency changed"))?;
            if image.reference != service.image || local_image(&service.image)? != image.id {
                return Err(store::error("Compose image identity changed"));
            }
        }
        if profiles != self.profiles {
            return Err(store::error("Compose profiles changed"));
        }
        empty_project(&self.project)?;
        self.pinned_config(&config)
    }

    pub fn preflight(&self, root: &Root, checkout: &Checkout) -> io::Result<()> {
        let dir = root.open()?;
        self.validate(&dir)?;
        map_checkout(checkout, &self.file)?;
        self.check(&dir, &self.file).map(|_| ())
    }

    pub fn start(&self, root: &Root, checkout: &Checkout) -> io::Result<()> {
        let dir = root.open()?;
        self.validate(&dir)?;
        let file = map_checkout(checkout, &self.file)?;
        let reviewed = self.check(&dir, &file)?;
        let mut command = self.command(&root.path.join(file))?;
        let output = tools::exchange(
            command
                .args([
                    "up",
                    "--detach",
                    "--no-build",
                    "--pull",
                    "never",
                    "--no-recreate",
                    "--no-deps",
                    "--",
                ])
                .args(self.images.keys()),
            30,
            32 * 1024,
            Some(reviewed),
        )?;
        if output.status.success() {
            Ok(())
        } else {
            Err(store::error(
                "Compose failed to start the approved services",
            ))
        }
    }

    pub fn ready(&self, root: &Root, checkout: &Checkout) -> io::Result<bool> {
        let relative = map_checkout(checkout, &self.file)?;
        let dir = root.open()?;
        let (config, digest) = config(&dir, &relative)?;
        if digest != self.digest {
            return Err(store::error("Compose file changed after the start"));
        }
        let reviewed = self.pinned_config(&config)?;
        let output = tools::exchange(
            self.command(&root.path.join(relative))?
                .args(["ps", "--format", "json"]),
            6,
            32 * 1024,
            Some(reviewed),
        )?;
        if !output.status.success() {
            return Err(store::error("Compose status is unavailable"));
        }
        let mut running = BTreeSet::new();
        for entry in
            serde_json::Deserializer::from_slice(&output.bytes).into_iter::<serde_json::Value>()
        {
            let value = entry?;
            if value.is_array() {
                for item in value.as_array().unwrap() {
                    readiness(item, &mut running);
                }
            } else {
                readiness(&value, &mut running);
            }
        }
        Ok(self.images.keys().all(|service| running.contains(service)))
    }

    fn pinned_config(&self, config: &Config) -> io::Result<Vec<u8>> {
        let mut services = serde_json::Map::new();
        for (name, image) in &self.images {
            let service = config
                .services
                .get(name)
                .ok_or_else(|| store::error("Compose dependency changed"))?;
            let mut value = serde_json::json!({
                "image":image.id, "init":service._init,
                "network_mode":"none",
            });
            if !service.depends_on.is_empty() {
                value["depends_on"] = serde_json::json!(service.depends_on);
            }
            if !service.profiles.is_empty() {
                value["profiles"] = serde_json::json!(service.profiles);
            }
            services.insert(name.clone(), value);
        }
        Ok(serde_json::to_vec(
            &serde_json::json!({"services":services}),
        )?)
    }

    fn command(&self, file: &Path) -> io::Result<Command> {
        let mut command = docker();
        command
            .args([
                "compose",
                "--env-file",
                "/dev/null",
                "--project-name",
                &self.project,
                "--project-directory",
            ])
            .arg(file.parent().ok_or(io::ErrorKind::InvalidInput)?)
            .args(["--file", "-"]);
        for profile in &self.profiles {
            command.args(["--profile", profile]);
        }
        Ok(command)
    }
}

fn readiness(value: &serde_json::Value, running: &mut BTreeSet<String>) {
    if value["State"] == "running"
        && matches!(value["Health"].as_str().unwrap_or(""), "" | "healthy")
    {
        if let Some(service) = value["Service"].as_str() {
            running.insert(service.into());
        }
    }
}
