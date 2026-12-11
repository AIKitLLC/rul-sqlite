package xray.agent;

import java.lang.instrument.ClassFileTransformer;
import java.security.ProtectionDomain;
import java.util.ArrayList;
import java.util.List;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;
import org.objectweb.asm.commons.AdviceAdapter;

/**
 * Bytecode weaving for Slice 2 (ASM). Only classes under the
 * configured package prefixes are touched (the fixtures in v1);
 * everything else — JDK, the agent itself, the launcher — runs
 * natively.
 *
 * Rewrites, per class:
 * <ul>
 *   <li>{@code MONITORENTER} → {@code XRayRuntime.lock(obj, loc)};
 *       {@code MONITOREXIT} → {@code XRayRuntime.unlock(obj, loc)}.
 *       Both opcodes consume exactly the object reference, and the
 *       woven call consumes it plus an {@code ldc} location string,
 *       so the operand stack shape is preserved.</li>
 *   <li>{@code synchronized} methods: the ACC_SYNCHRONIZED flag is
 *       cleared and the method body is wrapped in lock/unlock on
 *       {@code this} (or the class object for static methods) at
 *       entry / every exit — the virtual monitor replaces the real
 *       one entirely.</li>
 *   <li>Call sites: {@code Object.wait/notify/notifyAll} →
 *       {@code XRayRuntime.doWait/doNotify/doNotifyAll};
 *       {@code Thread.start} → {@code threadStart};
 *       {@code Thread.join} → {@code threadJoin} (timed joins lose
 *       their timeout — v1 limitation);
 *       {@code System.currentTimeMillis/nanoTime} →
 *       {@code virtualTimeMillis/virtualNanoTime}.</li>
 *   <li>{@code run()V} methods (thread bodies): {@code threadBegin()}
 *       at entry, {@code threadEnd()} at every exit. This is what
 *       makes a child's first step scheduler-controlled; v1
 *       therefore requires thread bodies to be named
 *       {@code Runnable}/{@code Thread} classes in the woven
 *       packages — a lambda body's synthetic method gets its sync
 *       points woven but has no begin/end hooks (documented
 *       limitation, see the Slice 2 design doc).</li>
 * </ul>
 *
 * Locations are {@code SourceFile.java:line} taken from the line
 * number table at the rewrite site (fixtures are compiled with
 * {@code -g}).
 */
public final class XRayTransformer implements ClassFileTransformer {

    private static final String RUNTIME = "xray/agent/XRayRuntime";

    private final List<String> prefixes = new ArrayList<>(); // internal-name prefixes

    public XRayTransformer(String agentArgs) {
        if (agentArgs != null) {
            for (String kv : agentArgs.split(",")) {
                String[] parts = kv.split("=", 2);
                if (parts.length == 2 && parts[0].trim().equals("pkgs")) {
                    for (String p : parts[1].split(":")) {
                        prefixes.add(p.trim().replace('.', '/') + "/");
                    }
                }
            }
        }
        if (prefixes.isEmpty()) prefixes.add("xray/fixture/");
    }

    @Override
    public byte[] transform(ClassLoader loader, String className, Class<?> classBeingRedefined,
                            ProtectionDomain protectionDomain, byte[] classfileBuffer) {
        if (className == null) return null;
        boolean targeted = false;
        for (String p : prefixes) if (className.startsWith(p)) { targeted = true; break; }
        if (!targeted) return null;
        try {
            ClassReader cr = new ClassReader(classfileBuffer);
            ClassWriter cw = new ClassWriter(cr, ClassWriter.COMPUTE_FRAMES) {
                @Override
                protected String getCommonSuperClass(String type1, String type2) {
                    // Fixtures only extend Object / implement Runnable;
                    // avoid classloading surprises in the agent.
                    return "java/lang/Object";
                }
            };
            cr.accept(new WeaveClass(cw, className), ClassReader.EXPAND_FRAMES);
            return cw.toByteArray();
        } catch (Throwable t) {
            System.err.println("xray: failed to weave " + className + ": " + t);
            return null;
        }
    }

    private static final class WeaveClass extends ClassVisitor {
        private final String className;
        private String sourceFile;

        WeaveClass(ClassVisitor cv, String className) {
            super(Opcodes.ASM9, cv);
            this.className = className;
        }

        @Override
        public void visitSource(String source, String debug) {
            sourceFile = source;
            super.visitSource(source, debug);
        }

        @Override
        public MethodVisitor visitMethod(int access, String name, String descriptor,
                                         String signature, String[] exceptions) {
            boolean sync = (access & Opcodes.ACC_SYNCHRONIZED) != 0;
            int newAccess = sync ? access & ~Opcodes.ACC_SYNCHRONIZED : access;
            MethodVisitor mv = super.visitMethod(newAccess, name, descriptor, signature, exceptions);
            if (mv == null) return null;
            return new WeaveMethod(mv, access, name, descriptor, className,
                                    sourceFile, sync, name.equals("run") && descriptor.equals("()V"));
        }
    }

    private static final class WeaveMethod extends AdviceAdapter {
        private final String className;
        private final String methodName;
        private final String sourceFile;
        private final boolean syncMethod;
        private final boolean isRun;
        private int currentLine = 0;

        WeaveMethod(MethodVisitor mv, int access, String name, String descriptor,
                    String className, String sourceFile, boolean syncMethod, boolean isRun) {
            super(Opcodes.ASM9, mv, access, name, descriptor);
            this.className = className;
            this.methodName = name;
            this.sourceFile = sourceFile;
            this.syncMethod = syncMethod;
            this.isRun = isRun;
        }

        private String loc() {
            String file = sourceFile != null ? sourceFile : className.substring(className.lastIndexOf('/') + 1) + ".java";
            return file + ":" + currentLine;
        }

        private void loadLockTarget() {
            if ((methodAccess & Opcodes.ACC_STATIC) != 0) {
                visitLdcInsn(Type.getObjectType(className));
            } else {
                visitVarInsn(Opcodes.ALOAD, 0);
            }
        }

        @Override
        protected void onMethodEnter() {
            if (isRun) {
                visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "threadBegin", "()V", false);
            }
            if (syncMethod) {
                loadLockTarget();
                visitLdcInsn(className + "." + methodName);
                visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "lock", "(Ljava/lang/Object;Ljava/lang/String;)V", false);
            }
        }

        @Override
        protected void onMethodExit(int opcode) {
            if (syncMethod) {
                loadLockTarget();
                visitLdcInsn(className + "." + methodName);
                visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "unlock", "(Ljava/lang/Object;Ljava/lang/String;)V", false);
            }
            if (isRun) {
                visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "threadEnd", "()V", false);
            }
        }

        @Override
        public void visitLineNumber(int line, Label start) {
            currentLine = line;
            super.visitLineNumber(line, start);
        }

        @Override
        public void visitInsn(int opcode) {
            if (opcode == Opcodes.MONITORENTER) {
                visitLdcInsn(loc());
                visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "lock",
                                "(Ljava/lang/Object;Ljava/lang/String;)V", false);
            } else if (opcode == Opcodes.MONITOREXIT) {
                visitLdcInsn(loc());
                visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "unlock",
                                "(Ljava/lang/Object;Ljava/lang/String;)V", false);
            } else {
                super.visitInsn(opcode);
            }
        }

        @Override
        public void visitMethodInsn(int opcode, String owner, String name, String descriptor, boolean isInterface) {
            if (owner.startsWith("xray/agent/")) { // never rewrite our own calls
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return;
            }
            // Object.wait / notify / notifyAll
            if (opcode == Opcodes.INVOKEVIRTUAL && owner.equals("java/lang/Object")) {
                if (name.equals("wait") && descriptor.equals("()V")) {
                    visitLdcInsn(loc());
                    visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "doWait",
                                    "(Ljava/lang/Object;Ljava/lang/String;)V", false);
                    return;
                }
                if (name.equals("wait") && descriptor.equals("(J)V")) {
                    visitLdcInsn(loc());
                    visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "doWait",
                                    "(Ljava/lang/Object;JLjava/lang/String;)V", false);
                    return;
                }
                if (name.equals("wait") && descriptor.equals("(JI)V")) {
                    visitLdcInsn(loc());
                    visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "doWait",
                                    "(Ljava/lang/Object;JILjava/lang/String;)V", false);
                    return;
                }
                if (name.equals("notify") && descriptor.equals("()V")) {
                    visitLdcInsn(loc());
                    visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "doNotify",
                                    "(Ljava/lang/Object;Ljava/lang/String;)V", false);
                    return;
                }
                if (name.equals("notifyAll") && descriptor.equals("()V")) {
                    visitLdcInsn(loc());
                    visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "doNotifyAll",
                                    "(Ljava/lang/Object;Ljava/lang/String;)V", false);
                    return;
                }
            }
            // Thread.start / join
            if (opcode == Opcodes.INVOKEVIRTUAL && owner.equals("java/lang/Thread")) {
                if (name.equals("start") && descriptor.equals("()V")) {
                    visitLdcInsn(loc());
                    visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "threadStart",
                                    "(Ljava/lang/Thread;Ljava/lang/String;)V", false);
                    return;
                }
                if (name.equals("join") && descriptor.equals("()V")) {
                    visitLdcInsn(loc());
                    visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "threadJoin",
                                    "(Ljava/lang/Thread;Ljava/lang/String;)V", false);
                    return;
                }
                if (name.equals("join") && descriptor.equals("(J)V")) {
                    // Timed join: v1 drops the timeout (documented).
                    visitInsn(Opcodes.POP2);
                    visitLdcInsn(loc());
                    visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "threadJoin",
                                    "(Ljava/lang/Thread;Ljava/lang/String;)V", false);
                    return;
                }
                if (name.equals("join") && descriptor.equals("(JI)V")) {
                    visitInsn(Opcodes.POP2);
                    visitInsn(Opcodes.POP);
                    visitLdcInsn(loc());
                    visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "threadJoin",
                                    "(Ljava/lang/Thread;Ljava/lang/String;)V", false);
                    return;
                }
            }
            // System.currentTimeMillis / nanoTime
            if (opcode == Opcodes.INVOKESTATIC && owner.equals("java/lang/System")) {
                if (name.equals("currentTimeMillis") && descriptor.equals("()J")) {
                    visitLdcInsn(loc());
                    visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "virtualTimeMillis",
                                    "(Ljava/lang/String;)J", false);
                    return;
                }
                if (name.equals("nanoTime") && descriptor.equals("()J")) {
                    visitLdcInsn(loc());
                    visitMethodInsn(Opcodes.INVOKESTATIC, RUNTIME, "virtualNanoTime",
                                    "(Ljava/lang/String;)J", false);
                    return;
                }
            }
            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
        }
    }
}
