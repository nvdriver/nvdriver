// Decompile the direct callees of the Perf Load (_nv050987rm) and the
// P-state notification path, so their PMU command posts can be read.
import ghidra.app.script.GhidraScript;
import ghidra.app.cmd.disassemble.DisassembleCommand;
import ghidra.app.cmd.function.CreateFunctionCmd;
import ghidra.app.decompiler.*;
import ghidra.program.model.address.*;
import ghidra.program.model.listing.Function;
import ghidra.program.model.symbol.*;
import java.nio.file.*;

public class DumpPerfLoad extends GhidraScript {
    private static final String[] NAMES = {
        "_nv050526rm", "_nv050772rm", "_nv050392rm", "_nv050983rm",
        "_nv050328rm", "_nv050337rm", "_nv050553rm", "_nv050510rm",
        "_nv050996rm", "_nv051039rm", "_nv050733rm", "_nv054140rm",
        "_nv054141rm", "_nv050409rm", "_nv050364rm", "_nv050801rm",
        "_nv015014rm", "_nv015018rm", "_nv015019rm"
    };
    private String dec(Function f) {
        DecompInterface i = new DecompInterface();
        i.toggleCCode(true);
        i.toggleSyntaxTree(true);
        i.openProgram(currentProgram);
        DecompileResults r = i.decompileFunction(f, 120, monitor);
        i.dispose();
        return r != null && r.decompileCompleted() ? r.getDecompiledFunction().getC() : "fail\n";
    }
    @Override
    public void run() throws Exception {
        StringBuilder sb = new StringBuilder();
        int done = 0, missing = 0;
        for (String n : NAMES) {
            sb.append("===== ").append(n).append(" =====\n");
            Symbol sym = null;
            for (Symbol s : currentProgram.getSymbolTable().getSymbols(n)) { sym = s; break; }
            if (sym == null) { sb.append("MISSING\n\n"); missing++; continue; }
            Address a = sym.getAddress();
            AddressSet set = new AddressSet(a, a.add(0x900));
            new DisassembleCommand(set, null, true).applyTo(currentProgram, monitor);
            Function f = currentProgram.getFunctionManager().getFunctionAt(a);
            if (f == null) {
                new CreateFunctionCmd(null, a, set, SourceType.USER_DEFINED).applyTo(currentProgram, monitor);
                f = currentProgram.getFunctionManager().getFunctionAt(a);
            }
            sb.append("@ ").append(a).append("\n").append(f != null ? dec(f) : "no function\n").append("\n");
            done++;
        }
        Files.write(Paths.get("/home/master/analysis/ghidra-gv100/perf-load-dump.txt"), sb.toString().getBytes());
        println("wrote perf-load-dump.txt: " + done + " decompiled, " + missing + " missing");
    }
}
