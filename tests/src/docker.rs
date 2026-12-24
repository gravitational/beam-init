#![allow(clippy::disallowed_types)]

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{LazyLock, Mutex};

static IMAGE_MAP: LazyLock<Mutex<HashMap<PathBuf, Image>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

const MANIFEST_DIR: &str = env!("CARGO_MANIFEST_DIR");

#[derive(Clone, Debug)]
pub struct Image {
    tag: String,
}

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    mounts: Vec<(PathBuf, PathBuf)>,
    beam_init_args: Vec<OsString>,
    memory: Option<String>,
}

impl RunOptions {
    pub fn mount(mut self, src: PathBuf, dst: PathBuf) -> Self {
        self.mounts.push((src, dst));
        self
    }

    pub fn beam_init_args<I, A>(mut self, args: I) -> Self
    where
        I: Iterator<Item = A>,
        A: Into<OsString>,
    {
        self.beam_init_args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn memory(mut self, mem: impl ToString) -> Self {
        self.memory = Some(mem.to_string());
        self
    }
}

impl Image {
    pub fn build(dockerfile: impl AsRef<Path>) -> Self {
        let workspace_root = PathBuf::from(MANIFEST_DIR).join("..");
        let dockerfile = workspace_root.join(dockerfile);
        let mut image_map = IMAGE_MAP.lock().unwrap();

        if let Some(image) = image_map.get(&dockerfile) {
            return image.clone();
        }

        let tag = format!(
            "beam-init-test-{}",
            dockerfile.file_stem().unwrap().display()
        );

        let output = Command::new("docker")
            .arg("build")
            .arg("-t")
            .arg(&tag)
            .arg("-f")
            .arg(&dockerfile)
            .arg(workspace_root)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .output()
            .unwrap();

        assert!(output.status.success());

        let image = Image { tag };
        image_map.insert(dockerfile, image.clone());
        image
    }

    pub fn run(&self, script: &str) -> Container {
        self.run_with_options(script, RunOptions::default())
    }

    pub fn run_with_options(&self, script: &str, options: RunOptions) -> Container {
        let common_path = PathBuf::from(MANIFEST_DIR).join("tests").join("common.py");
        let common_path = common_path.to_str().unwrap();
        let script_path = PathBuf::from(MANIFEST_DIR).join("tests").join(script);
        let script_path = script_path.to_str().unwrap();

        let mut cmd = Command::new("docker");

        cmd.arg("run").arg("-i").arg("--rm");
        if let Some(size) = options.memory {
            cmd.arg(format!("--memory={size}"));
        }
        cmd.arg("-v")
            .arg(format!("{common_path}:/mnt/common.py:ro"));
        cmd.arg("-v")
            .arg(format!("{script_path}:/mnt/script.py:ro"));
        for (src, dst) in options.mounts {
            cmd.arg("-v")
                .arg(format!("{}:{}:ro", src.display(), dst.display()));
        }
        cmd.arg("--env=PYTHONUNBUFFERED=1");

        cmd.arg(&self.tag);
        cmd.args(options.beam_init_args);
        cmd.arg("python3").arg("/mnt/script.py");
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        Container {
            child: cmd.spawn().unwrap(),
        }
    }
}

pub struct Container {
    child: Child,
}

impl Container {
    pub fn wait(self) -> Output {
        let output = self.child.wait_with_output().unwrap();
        if !output.status.success() {
            panic!(
                "program failed with {}\nstdout:\n{}\n\nstderr:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }

        println!(
            "stdout:\n{}\n\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );

        output
    }

    pub fn wait_expect_code(self, exit_code: i32) -> Output {
        let output = self.child.wait_with_output().unwrap();
        if output.status.code() != Some(exit_code) {
            panic!(
                "program exited with {}, expected exit code {exit_code}\nstdout:\n{}\n\nstderr:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        output
    }
}
