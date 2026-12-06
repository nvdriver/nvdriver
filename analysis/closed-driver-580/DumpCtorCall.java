// Find MOV reg, [base+0x140] (or +0x160) followed by CALL reg within 8
// instructions: the generic client init that calls the registered constructor.
import ghidra.app.script.GhidraScript;
import ghidra.program.model.address.*;
import ghidra.program.model.listing.*;
import ghidra.program.model.lang.Register;
import ghidra.program.model.scalar.Scalar;
import java.nio.file.*;

public class DumpCtorCall extends GhidraScript {
    private boolean hasScalar(Instruction ins, int op, long v) {
        for (Object o : ins.getOpObjects(op)) {
            if (o instanceof Scalar && ((Scalar) o).getValue() == v) return true;
        }
        return false;
    }
    private String fn(Address a) {
        Function f = currentProgram.getFunctionManager().getFunctionContaining(a);
        return f == null ? "?" : f.getName() + "@" + f.getEntryPoint();
    }
    @Override
    public void run() throws Exception {
        StringBuilder sb = new StringBuilder();
        InstructionIterator it = currentProgram.getListing().getInstructions(true);
        int hits = 0;
        while (it.hasNext()) {
            Instruction ins = it.next();
            if (!ins.getMnemonicString().equalsIgnoreCase("MOV")) continue;
            boolean m140 = hasScalar(ins, 1, 0x140);
            boolean m160 = hasScalar(ins, 1, 0x160);
            if (!m140 && !m160) continue;
            Register dest = null;
            for (Object o : ins.getOpObjects(0)) {
                if (o instanceof Register) dest = (Register) o;
            }
            if (dest == null) continue;
            Instruction next = ins;
            for (int i = 0; i < 8; i++) {
                next = currentProgram.getListing().getInstructionAfter(next.getAddress());
                if (next == null) break;
                if (!next.getMnemonicString().equalsIgnoreCase("CALL")) continue;
                for (Object o : next.getOpObjects(0)) {
                    if (o instanceof Register && ((Register) o).getName().equals(dest.getName())) {
                        sb.append(m140 ? "140 " : "160 ").append(ins.getAddress()).append(" ")
                          .append(ins).append(" -> ").append(next.getAddress()).append(" ")
                          .append(next).append(" fn=").append(fn(next.getAddress())).append("\n");
                        hits++;
                    }
                }
            }
        }
        sb.append("\nhits=").append(hits).append("\n");
        Files.write(Paths.get("/home/master/analysis/ghidra-gv100/ctor-call-dump.txt"), sb.toString().getBytes());
        println("wrote ctor-call-dump.txt: " + hits + " hits");
    }
}
