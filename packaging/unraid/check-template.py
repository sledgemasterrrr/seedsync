"""Checks the Unraid template: valid XML, the fields Community Applications
expects, and the paths, port and variables SeedSync Revamped needs."""

import sys
import xml.etree.ElementTree as ET
from pathlib import Path

path = Path(sys.argv[1] if len(sys.argv) > 1 else Path(__file__).with_name("seedsync-revamped.xml"))
root = ET.parse(path).getroot()
errors = []

if root.tag != "Container" or root.get("version") != "2":
    errors.append('root must be <Container version="2">')
for tag in ["Name", "Repository", "Overview", "Category", "WebUI", "TemplateURL", "Icon", "Support", "Project"]:
    if not (root.findtext(tag) or "").strip():
        errors.append(f"<{tag}> is missing or empty")

configs = {c.get("Target"): c for c in root.findall("Config")}
need = {"8800": "Port", "/config": "Path", "/downloads": "Path", "PUID": "Variable", "PGID": "Variable"}
for target, kind in need.items():
    c = configs.get(target)
    if c is None:
        errors.append(f"no Config for {target}")
    elif c.get("Type") != kind:
        errors.append(f"{target} must be Type={kind}")
for c in root.findall("Config"):
    for attr in ["Name", "Target", "Type", "Display", "Required", "Mask"]:
        if c.get(attr) is None:
            errors.append(f"Config {c.get('Target')} has no {attr}")
if not (root.findtext("TemplateURL") or "").endswith("/" + path.name):
    errors.append("TemplateURL does not point at this file")
icon = (root.findtext("Icon") or "").rsplit("/", 1)[-1]
if not path.with_name(icon).is_file():
    errors.append(f"icon {icon} is not next to the template")

if errors:
    print("\n".join(f"error: {e}" for e in errors))
    sys.exit(1)
print(f"{path.name}: ok ({len(configs)} settings)")
