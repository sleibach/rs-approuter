"""Render lab templates outside source control. Accept hostnames only."""
import argparse
import re
from pathlib import Path

root = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
for field in ("app-name", "xsuaa-host", "ias-host", "catalog-host"):
    parser.add_argument("--" + field, required=True)
args = parser.parse_args()
label = r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?"
if not re.fullmatch(label, args.app_name):
    parser.error("Use a lowercase DNS label for the application name")
hosts = [args.xsuaa_host, args.ias_host, args.catalog_host]
for host in hosts:
    if len(host) > 253 or not re.fullmatch(label + r"(?:\." + label + r")+", host):
        parser.error("Supply a hostname without protocol, path or port")
if len(set(hosts)) != 3:
    parser.error("Use three distinct hosts")
values = dict(zip(["login.example.com", "identity.example.com", "catalog.example.com"], hosts))
values["router-example-app"] = args.app_name
out = root / "target/cf"
out.mkdir(parents=True, exist_ok=True)
pattern = re.compile("|".join(map(re.escape, values)))
for template in (root / "e2e/cf").glob("*"):
    if template.suffix in (".yml", ".json"):
        rendered = pattern.sub(lambda match: values[match.group()], template.read_text())
        (out / template.name).write_text(rendered)
print("Created target/cf")
