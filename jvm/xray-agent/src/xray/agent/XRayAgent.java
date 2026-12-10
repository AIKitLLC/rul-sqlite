package xray.agent;

import java.lang.instrument.Instrumentation;

/**
 * Agent entry point. Usage:
 * <pre>
 *   java -javaagent:xray-agent.jar=pkgs=xray.fixture -cp ... xray.agent.Launcher ...
 * </pre>
 * Agent argument {@code pkgs} is a colon-separated list of package
 * names to weave (default {@code xray.fixture}).
 */
public final class XRayAgent {
    private XRayAgent() {}

    public static void premain(String agentArgs, Instrumentation inst) {
        inst.addTransformer(new XRayTransformer(agentArgs), true);
    }
}
