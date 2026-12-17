use std::net::IpAddr;
use std::process::Output;

use super::DockerError;

#[derive(Clone, Copy)]
pub enum AppNetwork<'a> {
    Compose(&'a str),
    Single(&'a str),
}

impl AppNetwork<'_> {
    pub(super) fn name(self) -> String {
        match self {
            Self::Compose(project) => format!("{project}_default"),
            Self::Single(name) => name.to_owned(),
        }
    }

    pub(super) fn gateway(
        self,
        mut run: impl FnMut(&[&str]) -> std::io::Result<Output>,
    ) -> Result<IpAddr, DockerError> {
        let name = self.name();
        let inspect = [
            "network",
            "inspect",
            "--format",
            "{{range .IPAM.Config}}{{println .Gateway}}{{end}}",
            &name,
        ];
        let step = format!("failed to inspect gateway for '{name}'");
        let mut result = run(&inspect).map_err(|error| DockerError::spawn(&step, error))?;
        if !result.status.success()
            && let Self::Compose(project) = self
        {
            let create = run(&[
                "network",
                "create",
                "--label",
                &format!("com.docker.compose.project={project}"),
                "--label",
                "com.docker.compose.network=default",
                &name,
            ])
            .map_err(|error| DockerError::spawn("failed to create Compose network", error))?;
            result = run(&inspect).map_err(|error| DockerError::spawn(&step, error))?;
            if !create.status.success() && !result.status.success() {
                return Err(DockerError::refused(
                    format!("failed to create Compose network '{name}'"),
                    &create,
                ));
            }
        }
        if !result.status.success() {
            return Err(DockerError::refused(step, &result));
        }
        String::from_utf8_lossy(&result.stdout)
            .lines()
            .filter_map(|line| line.parse::<IpAddr>().ok())
            .min_by_key(IpAddr::is_ipv6)
            .ok_or_else(|| {
                DockerError::Unavailable(format!("Docker reported no gateway for '{name}'"))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn answer(status: i32, value: &str) -> std::io::Result<Output> {
        Ok(Output {
            status: std::process::ExitStatus::from_raw(status << 8),
            stdout: value.into(),
            stderr: vec![],
        })
    }

    #[test]
    fn first_deploy_creates_a_compose_owned_network_and_reads_its_gateway() {
        let mut calls = 0;
        let gateway = AppNetwork::Compose("sf-app-demo")
            .gateway(|args| {
                calls += 1;
                assert_eq!(args.last(), Some(&"sf-app-demo_default"));
                match calls {
                    1 => answer(1, ""),
                    2 => {
                        assert_eq!(args[1], "create");
                        assert!(args.contains(&"com.docker.compose.project=sf-app-demo"));
                        assert!(args.contains(&"com.docker.compose.network=default"));
                        answer(0, "network-id")
                    }
                    3 => answer(0, "fd00::1\n192.168.80.1\n"),
                    _ => panic!(),
                }
            })
            .unwrap();
        assert_eq!(gateway.to_string(), "192.168.80.1");
    }

    #[test]
    fn existing_bridges_are_only_inspected_and_must_have_a_gateway() {
        for (network, name) in [
            (AppNetwork::Single("app"), "app"),
            (AppNetwork::Compose("app"), "app_default"),
        ] {
            for address in ["10.0.0.1", "fd00::1", ""] {
                let result = network.gateway(|args| {
                    assert_eq!(args[1], "inspect");
                    assert_eq!(args.last(), Some(&name));
                    answer(0, address)
                });
                assert_eq!(result.ok(), address.parse().ok());
            }
        }
    }
}
