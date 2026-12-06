// Decompile the THERM INIT-client path: the class-0x25 node registrar and
// callbacks, the constructor, the group-header builder and the queue helpers.
import ghidra.app.script.GhidraScript;
import ghidra.app.cmd.disassemble.DisassembleCommand;
import ghidra.app.cmd.function.CreateFunctionCmd;
import ghidra.app.decompiler.*;
import ghidra.program.model.address.*;
import ghidra.program.model.listing.Function;
import ghidra.program.model.symbol.*;
import java.nio.file.*;

public class DumpThermClient extends GhidraScript {
    private static final String[] NAMES = {
        "_nv059142rm", "_nv016254rm", "_nv016255rm", "_nv059442rm",
        "_nv012207rm", "_nv016250rm", "_nv016243rm", "_nv016246rm",
        "_nv016251rm", "_nv016244rm", "_nv016245rm", "_nv053003rm",
        "_nv053004rm", "_nv052999rm", "_nv051824rm", "_nv017920rm",
        "_nv017916rm", "_nv017944rm", "_nv017936rm", "_nv059439rm",
        "_nv016252rm"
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
            AddressSet set = new AddressSet(a, a.add(0xA00));
            new DisassembleCommand(set, null, true).applyTo(currentProgram, monitor);
            Function f = currentProgram.getFunctionManager().getFunctionAt(a);
            if (f == null) {
                new CreateFunctionCmd(null, a, set, SourceType.USER_DEFINED).applyTo(currentProgram, monitor);
                f = currentProgram.getFunctionManager().getFunctionAt(a);
            }
            sb.append("@ ").append(a).append("\n").append(f != null ? dec(f) : "no function\n").append("\n");
            done++;
        }
        Files.write(Paths.get("/home/master/analysis/ghidra-gv100/therm-client-dump.txt"), sb.toString().getBytes());
        println("wrote therm-client-dump.txt: " + done + " decompiled, " + missing + " missing");
    }
}
