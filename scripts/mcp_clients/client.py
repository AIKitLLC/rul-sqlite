"""Test both MCP request styles over real stdio with the Python SDK."""
import asyncio
import json
from pathlib import Path
import sys
from mcp import ClientSession, StdioServerParameters, stdio_client

source = Path("crates/mcp/SKILL.md").read_text().split("```rul\n")[1].split("```")[0]


async def test(binary, modern):
    server = StdioServerParameters(command=str(Path(binary).resolve()), args=["--rows", "8"])
    async with stdio_client(server) as (rx, tx), ClientSession(rx, tx) as session:
        if modern:
            info = await session.discover()
            assert "2026-07-28" in info.supported_versions
            assert info.ttl_ms == 0 and info.cache_scope == "private"
            version = "2026-07-28"
        else:
            version = (await session.initialize()).protocol_version
            assert version in {
                "2024-11-05",
                "2025-03-26",
                "2025-06-18",
                "2025-11-25",
            }, f"unexpected legacy protocolVersion: {version}"
        listing = await session.list_tools()
        assert sorted(t.name for t in listing.tools) == ["rulite.execute", "rulite.search"]
        for error in (False, True):
            text = source.replace("cap 0x0", "cap 0x1") if error else source
            result = await session.call_tool("rulite.execute", arguments={
                "op": "run_rul", "arguments": {"columns": ["amount"], "source": text}})
            assert result.is_error is error
            if error:
                assert result.structured_content["code"] == "RUL-H001"
                assert result.structured_content["message"] == result.content[0].text
            else:
                assert result.structured_content["value"] == 42668
                assert json.loads(result.content[0].text) == result.structured_content
        print("Python SDK", version, "PASS", flush=True)


if __name__ == "__main__":
    asyncio.run(test(sys.argv[1], False))
    asyncio.run(test(sys.argv[1], True))
