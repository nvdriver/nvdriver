// Find the stores that install the THERM client hooks at +0x2f8 and +0x160.
// The close-out says the sites are in the unit-0x14 client constructor, not
// _nv059442rm. Scan every instruction whose text references 0x2f8 or 0x160
// with a memory operand, print the containing function, and decompile each
// unique containing function once.
import ghidra.app.script.GhidraScript;
import ghidra.app.decompiler.*;
import ghidra.program.model.address.*;
import ghidra.program.model.listing.*;
import ghidra.program.model.symbol.*;
import java.nio.file.*;
import java.util.*;

public class DumpClientStores extends GhidraScript {
    private String dec(Function f) {
        DecompInterface i = new DecompInterface();
        i.toggleCCode(true);
        i.toggleSyntaxTree(true);
        i.openProgram(currentProgram);
        DecompileResults r = i.decompileFunction(f, 180, monitor);
        i.dispose();
        return r != null && r.decompileCompleted() ? r.getDecompiledFunction().getC() : "fail\n";
    }
    private boolean ref(Instruction ins, String hex) {
        String s = ins.toString();
        return s.contains(hex) && s.contains("[");
    }
    @Override
    public void run() throws Exception {
        StringBuilder sb = new StringBuilder();
        LinkedHashMap<Address, Function> funcs = new LinkedHashMap<>();
        int hits = 0;
        InstructionIterator it = currentProgram.getListing().getInstructions(true);
        while (it.hasNext()) {
            Instruction ins = it.next();
            boolean a = ref(ins, "0x2f8");
            boolean b = ref(ins, "0x160");
            if (!a && !b) continue;
            Function f = currentProgram.getFunctionManager().getFunctionContaining(ins.getAddress());
            sb.append(ins.getAddress()).append("  ").append(a ? "2f8 " : "160 ").append(ins)
              .append("  fn=").append(f != null ? f.getName() : "?")
              .append(" @").append(f != null ? f.getEntryPoint() : "?").append("\n");
            if (f != null) funcs.put(f.getEntryPoint(), f);
            hits++;
            if (hits >= 400) { sb.append("... capped at 400\n"); break; }
        }
        sb.append("\n===== unique containing functions: ").append(funcs.size()).append(" =====\n");
        int n = 0;
        for (Function f : funcs.values()) {
            if (n++ >= 16) { sb.append("... more functions omitted\n"); break; }
            sb.append("\n===== ").append(f.getName()).append(" @ ").append(f.getEntryPoint()).append(" =====\n");
            sb.append(dec(f)).append("\n");
        }
        Files.write(Paths.get("/home/master/analysis/ghidra-gv100/client-stores-dump.txt"), sb.toString().getBytes());
        println("wrote client-stores-dump.txt: " + hits + " hits, " + funcs.size() + " functions");
    }
}
