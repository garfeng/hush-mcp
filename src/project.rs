use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct DetectedProject {
    pub kind: String,
    pub build_cmd: String,
    pub test_cmd: String,
    pub manifest: String,
}

pub fn detect_project(cwd: &Path) -> Option<DetectedProject> {
    if cwd.join("Cargo.toml").exists() {
        return Some(DetectedProject {
            kind: "rust".to_string(),
            build_cmd: "cargo build".to_string(),
            test_cmd: "cargo test".to_string(),
            manifest: "Cargo.toml".to_string(),
        });
    }
    if cwd.join("go.mod").exists() {
        return Some(DetectedProject {
            kind: "go".to_string(),
            build_cmd: "go build ./...".to_string(),
            test_cmd: "go test ./...".to_string(),
            manifest: "go.mod".to_string(),
        });
    }
    if let Ok(entries) = fs::read_dir(cwd) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.ends_with(".sln")
                || name.ends_with(".slnx")
                || name.ends_with(".csproj")
                || name.ends_with(".fsproj")
            {
                return Some(DetectedProject {
                    kind: "dotnet".to_string(),
                    build_cmd: "dotnet build --nologo".to_string(),
                    test_cmd: "dotnet test --nologo".to_string(),
                    manifest: name,
                });
            }
        }
    }
    if cwd.join("package.json").exists() {
        let pm = if cwd.join("pnpm-lock.yaml").exists() {
            "pnpm"
        } else if cwd.join("yarn.lock").exists() {
            "yarn"
        } else {
            "npm"
        };
        let build_cmd = if pm == "npm" {
            "npm run build".to_string()
        } else {
            format!("{} build", pm)
        };
        let test_cmd = format!("{} test", pm);
        return Some(DetectedProject {
            kind: "node".to_string(),
            build_cmd,
            test_cmd,
            manifest: "package.json".to_string(),
        });
    }
    if cwd.join("pyproject.toml").exists() || cwd.join("pytest.ini").exists() || cwd.join("setup.py").exists() {
        return Some(DetectedProject {
            kind: "python".to_string(),
            build_cmd: "python -m py_compile".to_string(),
            test_cmd: "pytest".to_string(),
            manifest: if cwd.join("pyproject.toml").exists() {
                "pyproject.toml".to_string()
            } else {
                "setup.py".to_string()
            },
        });
    }
    if cwd.join("CMakeLists.txt").exists() {
        return Some(DetectedProject {
            kind: "cmake".to_string(),
            build_cmd: "cmake --build build".to_string(),
            test_cmd: "ctest --test-dir build --output-on-failure".to_string(),
            manifest: "CMakeLists.txt".to_string(),
        });
    }
    if cwd.join("Makefile").exists() {
        return Some(DetectedProject {
            kind: "make".to_string(),
            build_cmd: "make".to_string(),
            test_cmd: "make test".to_string(),
            manifest: "Makefile".to_string(),
        });
    }
    if cwd.join("pom.xml").exists() {
        return Some(DetectedProject {
            kind: "maven".to_string(),
            build_cmd: "mvn compile".to_string(),
            test_cmd: "mvn test".to_string(),
            manifest: "pom.xml".to_string(),
        });
    }
    if cwd.join("build.gradle").exists() || cwd.join("build.gradle.kts").exists() {
        return Some(DetectedProject {
            kind: "gradle".to_string(),
            build_cmd: "./gradlew build -x test".to_string(),
            test_cmd: "./gradlew test".to_string(),
            manifest: "build.gradle".to_string(),
        });
    }
    None
}
